//! CLI-compatible init with secure ancestor creation and empty-directory
//! adoption. Existing initialized stores and symlinks are never adopted.

use crate::{
    init::{self, InitError},
    platform::rename_noreplace,
};
use rustix::{
    fd::{AsFd, OwnedFd},
    fs::{self, AtFlags, Dir, FileType, FlockOperation, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs::File,
    io::Write,
    os::unix::ffi::OsStrExt,
    path::{Component, Path},
};

const DIR: Mode = Mode::from_bits_retain(0o700);
const FILE: Mode = Mode::from_bits_retain(0o600);
const CONFIG_STAGE: &str = ".skillstore-init-store";
const CONFIG: &str = "store.json";

fn directory_flags() -> OFlags {
    OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn phase(what: &'static str) -> impl FnOnce(Errno) -> InitError {
    move |err| InitError::Io(what, err.into())
}

fn owned(fd: &impl AsFd, uid: u32) -> Result<(), InitError> {
    let stat = fs::fstat(fd).map_err(phase("inspect registry directory ownership"))?;
    if stat.st_uid != uid || stat.st_mode & 0o022 != 0 {
        return Err(InitError::UnsafeParent);
    }
    Ok(())
}

fn walk(path: &Path, uid: u32) -> Result<(OwnedFd, &OsStr), InitError> {
    // Parse/validate the entire path before mkdir; in particular, never act
    // on a path whose apparent destination changes through '..'.
    let mut components = path.components().peekable();
    let anchor = if matches!(components.peek(), Some(Component::RootDir)) {
        components.next();
        "/"
    } else {
        "."
    };
    let mut names = Vec::new();
    for component in components {
        match component {
            Component::Normal(name) if !name.as_bytes().contains(&0) => names.push(name),
            Component::CurDir => {}
            _ => return Err(InitError::InvalidDestination),
        }
    }
    let (destination, parent_path) = names.split_last().ok_or(InitError::InvalidDestination)?;
    let mut parent = fs::open(anchor, directory_flags(), Mode::empty())
        .map_err(phase("open registry path anchor"))?;
    for &name in parent_path {
        let st = fs::fstat(&parent).map_err(phase("inspect registry ancestor"))?;
        // Root-owned and user-owned ancestors are trusted, including
        // protected sticky temporary directories. Reject other writable
        // namespaces where a third party could replace an opened ancestor.
        if (st.st_uid != 0 && st.st_uid != uid)
            || (st.st_mode & 0o022 != 0 && st.st_mode & 0o1000 == 0)
        {
            return Err(InitError::UnsafeParent);
        }
        parent = match fs::openat(&parent, name, directory_flags(), Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => {
                // Disallow creating beneath a directory that an unrelated
                // account can mutate. Do not adopt a race winner's new path.
                owned(&parent, uid)?;
                match fs::mkdirat(&parent, name, DIR) {
                    Ok(()) => {}
                    Err(Errno::EXIST) => return Err(InitError::AlreadyExists),
                    Err(error) => return Err(phase("create missing registry ancestor")(error)),
                }
                let fd = fs::openat(&parent, name, directory_flags(), Mode::empty())
                    .map_err(phase("open new registry ancestor"))?;
                owned(&fd, uid)?;
                fs::fchmod(&fd, DIR).map_err(phase("set new ancestor permissions"))?;
                fs::fsync(&fd).map_err(phase("sync new registry ancestor"))?;
                fs::fsync(&parent).map_err(phase("sync new registry ancestor name"))?;
                fd
            }
            Err(error) => {
                return Err(phase("open registry ancestor without following symlinks")(
                    error,
                ))
            }
        };
    }
    owned(&parent, uid)?;
    Ok((parent, destination))
}

fn inventory(dir: &impl AsFd, expected: &[&[u8]]) -> Result<(), InitError> {
    // Bounded inspection: fail immediately on unknown names.
    let mut names = BTreeSet::new();
    let entries = Dir::read_from(dir).map_err(phase("read registry directory"))?;
    for entry in entries {
        let entry = entry.map_err(phase("read registry directory entry"))?;
        let name = entry.file_name().to_bytes();
        if matches!(name, b"." | b"..") {
            continue;
        }
        if !expected.contains(&name) || !names.insert(name.to_vec()) {
            return Err(InitError::AlreadyExists);
        }
    }
    if names.len() != expected.len() {
        return Err(InitError::AlreadyExists);
    }
    Ok(())
}

fn create_file(dir: &impl AsFd, name: &str) -> Result<File, InitError> {
    let flags = OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::CREATE | OFlags::EXCL;
    let fd = match fs::openat(dir, name, flags, FILE) {
        Ok(fd) => fd,
        Err(Errno::EXIST) => return Err(InitError::AlreadyExists),
        Err(error) => return Err(phase("create exclusive registry file")(error)),
    };
    fs::fchmod(&fd, FILE).map_err(phase("set private registry file permissions"))?;
    Ok(File::from(fd))
}

fn write_file(dir: &impl AsFd, name: &str, bytes: &[u8]) -> Result<File, InitError> {
    let mut file = create_file(dir, name)?;
    file.write_all(bytes)
        .map_err(|e| InitError::Io("write new registry file", e))?;
    file.sync_all()
        .map_err(|e| InitError::Io("sync new registry file", e))?;
    Ok(file)
}

fn same_entry(parent: &impl AsFd, name: &OsStr, fd: &impl AsFd) -> Result<(), InitError> {
    let actual = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(phase("recheck registry entry name before publication"))?;
    let expected = fs::fstat(fd).map_err(phase("recheck opened registry entry"))?;
    if actual.st_dev != expected.st_dev || actual.st_ino != expected.st_ino {
        return Err(InitError::AlreadyExists);
    }
    Ok(())
}

fn adopt(
    parent: &impl AsFd,
    name: &OsStr,
    uid: u32,
    reviewers: &[String],
    actor: &str,
    actor_kind: &str,
) -> Result<Value, InitError> {
    let root = fs::openat(parent, name, directory_flags(), Mode::empty()).map_err(phase(
        "open existing empty registry without following symlinks",
    ))?;
    owned(&root, uid)?;
    inventory(&root, &[])?;
    let (config, audit) = init::first_records(reviewers, actor, actor_kind)?;
    let config_bytes = serde_json::to_string_pretty(&config).map_err(InitError::Encode)? + "\n";
    let audit_bytes = serde_json::to_string(&audit).map_err(InitError::Encode)? + "\n";

    // This is the cooperating initializer reservation. In a partially
    // initialized pre-existing root, keep it rather than deleting any entry
    // that a concurrent writer might have acquired. Never publish store.json
    // until audit, package directories, and the private lock are durable.
    let lock = create_file(&root, ".lock")?;
    let lock = crate::platform::FlockGuard::acquire(lock, FlockOperation::NonBlockingLockExclusive)
        .map_err(phase("acquire exclusive new registry lock"))?;
    lock.sync_all()
        .map_err(|e| InitError::Io("sync new registry lock", e))?;
    inventory(&root, &[b".lock"])?;
    let mut opened = Vec::new();
    for child in ["skills", "proposals"] {
        match fs::mkdirat(&root, child, DIR) {
            Ok(()) => {}
            Err(Errno::EXIST) => return Err(InitError::AlreadyExists),
            Err(error) => return Err(phase("create registry data directory")(error)),
        }
        let fd = fs::openat(&root, child, directory_flags(), Mode::empty())
            .map_err(phase("open newly created registry data directory"))?;
        owned(&fd, uid)?;
        fs::fchmod(&fd, DIR).map_err(phase("set private registry data directory permissions"))?;
        fs::fsync(&fd).map_err(phase("sync registry data directory"))?;
        opened.push((child, fd));
    }
    let audit = write_file(&root, "audit.jsonl", audit_bytes.as_bytes())?;
    let stage = write_file(&root, CONFIG_STAGE, config_bytes.as_bytes())?;
    fs::fsync(&root).map_err(phase("sync complete registry before publication"))?;
    owned(parent, uid)?;
    owned(&root, uid)?;
    same_entry(parent, name, &root)?;
    inventory(
        &root,
        &[
            b".lock",
            b"skills",
            b"proposals",
            b"audit.jsonl",
            CONFIG_STAGE.as_bytes(),
        ],
    )?;
    for (name, fd) in &opened {
        same_entry(&root, OsStr::new(name), fd)?;
        inventory(fd, &[])?;
    }
    for (name, file) in [
        (".lock", &*lock),
        ("audit.jsonl", &audit),
        (CONFIG_STAGE, &stage),
    ] {
        same_entry(&root, OsStr::new(name), file)?;
        let stat = fs::fstat(file).map_err(phase("inspect private registry file"))?;
        if stat.st_uid != uid || stat.st_nlink != 1 || stat.st_mode & 0o077 != 0 {
            return Err(InitError::UnsafeParent);
        }
    }
    match rename_noreplace(&root, CONFIG_STAGE, &root, CONFIG) {
        Ok(()) => {}
        Err(Errno::EXIST) => return Err(InitError::AlreadyExists),
        Err(error) => return Err(phase("publish registry configuration")(error)),
    }
    fs::fsync(&root).map_err(|e| InitError::PublishedButNotSynced(e.into()))?;
    fs::fsync(parent).map_err(|e| InitError::PublishedButNotSynced(e.into()))?;
    Ok(config)
}

/// Adds the two ordinary Python CLI destination forms without changing the
/// experimental init profile. Safety intentionally differs from Python:
/// no symlink path components, privileged caller, or writable foreign parent.
pub fn init(
    path: impl AsRef<Path>,
    reviewers: &[String],
    actor: &str,
    actor_kind: &str,
) -> Result<Value, InitError> {
    let uid = geteuid().as_raw();
    if uid == 0 {
        return Err(InitError::PrivilegedCaller);
    }
    let (parent, name) = walk(path.as_ref(), uid)?;
    match fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Directory => {
            adopt(&parent, name, uid, reviewers, actor, actor_kind)
        }
        Ok(_) => Err(InitError::AlreadyExists),
        Err(Errno::NOENT) => init::init_at(&parent, name, reviewers, actor, actor_kind),
        Err(error) => Err(phase("check registry destination")(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs as disk,
        os::unix::fs::{symlink, MetadataExt, PermissionsExt},
    };

    fn fixture() -> tempfile::TempDir {
        tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap()
    }

    #[test]
    fn creates_ancestors_and_preserves_empty_destination_inode() {
        if geteuid().as_raw() == 0 {
            return;
        }
        let dir = fixture();
        let missing = dir.path().join("a/b/registry");
        let empty = dir.path().join("empty");
        disk::create_dir(&empty).unwrap();
        let before = disk::metadata(&empty).unwrap();
        for path in [&missing, &empty] {
            let config = init(path, &["b".into(), "a".into(), "b".into()], "a", "human").unwrap();
            let audit: Value =
                serde_json::from_slice(&disk::read(path.join("audit.jsonl")).unwrap()).unwrap();
            assert_eq!(config["policy"]["reviewers"], serde_json::json!(["a", "b"]));
            assert_eq!(
                audit["hash"].as_str(),
                Some(crate::audit::entry_hash(&audit).unwrap().as_str())
            );
            assert_eq!(audit["seq"], 0);
            assert_eq!(
                disk::metadata(path.join(".lock")).unwrap().mode() & 0o777,
                0o600
            );
            assert_eq!(disk::read_dir(path).unwrap().count(), 5);
            assert!(matches!(
                init(path, &[], "x", "human"),
                Err(InitError::AlreadyExists)
            ));
        }
        assert_eq!(before.ino(), disk::metadata(&empty).unwrap().ino());
        assert_eq!(before.mode(), disk::metadata(&empty).unwrap().mode());
    }

    #[test]
    fn refuses_nonempty_and_symlink_paths_without_touching_originals() {
        if geteuid().as_raw() == 0 {
            return;
        }
        let dir = fixture();
        let real = dir.path().join("real");
        let linked = dir.path().join("linked");
        disk::create_dir(&real).unwrap();
        disk::write(real.join("unrelated"), "preserve").unwrap();
        symlink(&real, &linked).unwrap();
        for rejected in [
            &real,
            &linked,
            &linked.join("nested/store"),
            &dir.path().join("x/../y"),
        ] {
            assert!(init(rejected, &[], "a", "human").is_err());
        }
        assert_eq!(disk::read(real.join("unrelated")).unwrap(), b"preserve");
        assert_eq!(disk::read_dir(&real).unwrap().count(), 1);
        assert!(!dir.path().join("x").exists());
        let writable = dir.path().join("writable");
        disk::create_dir(&writable).unwrap();
        disk::set_permissions(&writable, disk::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(
            init(&writable, &[], "a", "human"),
            Err(InitError::UnsafeParent)
        ));
        assert_eq!(disk::read_dir(&writable).unwrap().count(), 0);
    }

    #[test]
    fn empty_destination_has_one_exclusive_initializer() {
        if geteuid().as_raw() == 0 {
            return;
        }
        let dir = fixture();
        let root = dir.path().join("empty");
        disk::create_dir(&root).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let run = |who| {
            barrier.wait();
            init(&root, &[], who, "human")
        };
        let pair = std::thread::scope(|s| {
            let one = s.spawn(|| run("one"));
            let two = s.spawn(|| run("two"));
            (one.join().unwrap(), two.join().unwrap())
        });
        assert!(matches!(
            pair,
            (Ok(_), Err(InitError::AlreadyExists)) | (Err(InitError::AlreadyExists), Ok(_))
        ));
        assert_eq!(disk::read_dir(root).unwrap().count(), 5);
    }
}
