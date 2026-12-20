//! Read an ordinary skill directory without following links below its root.
//! Input paths and file data are handled by directory descriptor. The port
//! currently accepts UTF-8 names and caps directory depth and entries visited.

use crate::package::{path_check, File, Tree, MAX_FILES, MAX_FILE_BYTES, MAX_TOTAL_BYTES};
use rustix::{
    fd::AsFd,
    fs::{self, AtFlags, FileType, Mode, OFlags, Stat},
};
use std::{error::Error, fmt, io::Read, path::Path};

pub(crate) const MAX_DEPTH: usize = 96;
const MAX_ENTRIES: usize = 100_000;

#[derive(Debug)]
pub enum TreeError {
    Io(std::io::Error),
    Invalid(String),
}

impl fmt::Display for TreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "could not read skill directory: {err}"),
            Self::Invalid(error) => f.write_str(error),
        }
    }
}

impl Error for TreeError {}

impl From<rustix::io::Errno> for TreeError {
    fn from(error: rustix::io::Errno) -> Self {
        Self::Io(error.into())
    }
}

fn reject(message: impl Into<String>) -> TreeError {
    TreeError::Invalid(message.into())
}

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW
}

fn same_inode(first: &Stat, second: &Stat) -> bool {
    first.st_dev == second.st_dev && first.st_ino == second.st_ino
}

pub fn read_tree(path: impl AsRef<Path>) -> Result<Tree, TreeError> {
    let root = fs::open(path.as_ref(), directory_flags(), Mode::empty())?;
    read_tree_at(root)
}

pub(crate) fn read_tree_at(root: impl AsFd) -> Result<Tree, TreeError> {
    read_with_policy(root, Policy::Package)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn read_exact_tree_at(root: impl AsFd) -> Result<Tree, TreeError> {
    read_with_policy(root, Policy::Exact)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn read_sync_tree_at(root: impl AsFd) -> Result<Tree, TreeError> {
    read_with_policy(root, Policy::Sync)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Policy {
    Package,
    Exact,
    Sync,
}

fn read_with_policy(root: impl AsFd, policy: Policy) -> Result<Tree, TreeError> {
    let mut scan = Scan {
        policy,
        files: Tree::new(),
        total: 0,
        visited: 0,
    };
    scan.walk(&root, "", 0)?;
    Ok(scan.files)
}

struct Scan {
    policy: Policy,
    files: Tree,
    total: usize,
    visited: usize,
}

impl Scan {
    fn walk(&mut self, current: &impl AsFd, prefix: &str, depth: usize) -> Result<(), TreeError> {
        let sync = self.policy == Policy::Sync;
        let exact = self.policy == Policy::Exact;
        let max_depth = if sync { 32 } else { MAX_DEPTH };
        let max_entries = if sync { MAX_FILES } else { MAX_ENTRIES };
        if depth > max_depth {
            return Err(reject("package directory nesting limit exceeded"));
        }
        let original = sync.then(|| fs::fstat(current)).transpose()?;
        for entry in fs::Dir::read_from(current)? {
            let entry = entry?;
            let raw = entry.file_name();
            if matches!(raw.to_bytes(), b"." | b"..") {
                continue;
            }
            self.visited += 1;
            if self.visited > max_entries {
                return Err(reject("package directory entry limit exceeded"));
            }
            let name = raw
                .to_str()
                .map_err(|_| reject("package path is not UTF-8"))?;
            if sync && (name.starts_with('.') || path_check(name).is_err()) {
                return Err(reject("invalid skill file name"));
            }
            let relative = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };

            let listed = fs::statat(current, raw, AtFlags::SYMLINK_NOFOLLOW)?;
            match FileType::from_raw_mode(listed.st_mode) {
                FileType::Directory if !exact && name == "__pycache__" => {}
                FileType::Directory => {
                    let dir = fs::openat(current, raw, directory_flags(), Mode::empty())?;
                    if !same_inode(&listed, &fs::fstat(&dir)?) {
                        return Err(reject(format!(
                            "directory changed while opening: {relative}"
                        )));
                    }
                    let before = self.files.len();
                    self.walk(&dir, &relative, depth + 1)?;
                    if exact && self.files.len() == before {
                        return Err(reject(format!(
                            "stage has an unregistered empty directory: {relative}"
                        )));
                    }
                }
                FileType::RegularFile
                    if self.policy == Policy::Package && name.ends_with(".pyc") => {}
                FileType::RegularFile => {
                    path_check(&relative).map_err(|e| reject(e.to_string()))?;
                    if listed.st_size > MAX_FILE_BYTES as _ {
                        return Err(reject(format!(
                            "file too large (> {MAX_FILE_BYTES} bytes): {relative}"
                        )));
                    }
                    let fd = fs::openat(
                        current,
                        raw,
                        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                        Mode::empty(),
                    )?;
                    let opened = fs::fstat(&fd)?;
                    if FileType::from_raw_mode(opened.st_mode) != FileType::RegularFile
                        || !same_inode(&listed, &opened)
                        || ((exact || sync) && opened.st_nlink != 1)
                    {
                        return Err(reject(format!("file changed while opening: {relative}")));
                    }
                    let mut bytes = Vec::new();
                    let mut file = std::fs::File::from(fd);
                    (&mut file)
                        .take((MAX_FILE_BYTES + 1) as u64)
                        .read_to_end(&mut bytes)
                        .map_err(TreeError::Io)?;
                    if sync
                        && (!same_stamp(&opened, &fs::fstat(&file)?)
                            || !same_stamp(
                                &opened,
                                &fs::statat(current, raw, AtFlags::SYMLINK_NOFOLLOW)?,
                            ))
                    {
                        return Err(reject("skill file changed while reading"));
                    }
                    if sync && name.ends_with(".pyc") {
                        continue;
                    }
                    if bytes.len() > MAX_FILE_BYTES {
                        return Err(reject(format!(
                            "file too large (> {MAX_FILE_BYTES} bytes): {relative}"
                        )));
                    }
                    self.total += bytes.len();
                    if self.total > MAX_TOTAL_BYTES || self.files.len() >= MAX_FILES {
                        return Err(reject("package exceeds file count or total size limits"));
                    }
                    self.files.insert(
                        relative,
                        File {
                            content: bytes,
                            executable: opened.st_mode & 0o111 != 0,
                        },
                    );
                }
                FileType::Symlink => {
                    return Err(reject(format!("symlink not allowed: {relative}")))
                }
                _ => return Err(reject(format!("special file not allowed: {relative}"))),
            }
        }
        if let Some(original) = original {
            if !same_stamp(&original, &fs::fstat(current)?) {
                return Err(reject("skill directory changed while reading"));
            }
        }
        Ok(())
    }
}

fn same_stamp(before: &Stat, after: &Stat) -> bool {
    same_inode(before, after)
        && (before.st_mode, before.st_nlink, before.st_size)
            == (after.st_mode, after.st_nlink, after.st_size)
        && (
            before.st_mtime,
            before.st_mtime_nsec,
            before.st_ctime,
            before.st_ctime_nsec,
        ) == (
            after.st_mtime,
            after.st_mtime_nsec,
            after.st_ctime,
            after.st_ctime_nsec,
        )
}
