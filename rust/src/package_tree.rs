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
    read_with_policy(root, false)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn read_exact_tree_at(root: impl AsFd) -> Result<Tree, TreeError> {
    read_with_policy(root, true)
}

fn read_with_policy(root: impl AsFd, exact: bool) -> Result<Tree, TreeError> {
    let mut scan = Scan {
        exact,
        files: Tree::new(),
        total: 0,
        visited: 0,
    };
    scan.walk(&root, "", 0)?;
    Ok(scan.files)
}

struct Scan {
    exact: bool,
    files: Tree,
    total: usize,
    visited: usize,
}

impl Scan {
    fn walk(&mut self, current: &impl AsFd, prefix: &str, depth: usize) -> Result<(), TreeError> {
        if depth > MAX_DEPTH {
            return Err(reject("package directory nesting limit exceeded"));
        }
        for entry in fs::Dir::read_from(current)? {
            let entry = entry?;
            let raw = entry.file_name();
            if matches!(raw.to_bytes(), b"." | b"..") {
                continue;
            }
            self.visited += 1;
            if self.visited > MAX_ENTRIES {
                return Err(reject("package directory entry limit exceeded"));
            }
            let name = raw
                .to_str()
                .map_err(|_| reject("package path is not UTF-8"))?;
            let relative = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };

            let listed = fs::statat(current, raw, AtFlags::SYMLINK_NOFOLLOW)?;
            match FileType::from_raw_mode(listed.st_mode) {
                FileType::Directory if !self.exact && name == "__pycache__" => {}
                FileType::Directory => {
                    let dir = fs::openat(current, raw, directory_flags(), Mode::empty())?;
                    if !same_inode(&listed, &fs::fstat(&dir)?) {
                        return Err(reject(format!(
                            "directory changed while opening: {relative}"
                        )));
                    }
                    let before = self.files.len();
                    self.walk(&dir, &relative, depth + 1)?;
                    if self.exact && self.files.len() == before {
                        return Err(reject(format!(
                            "stage has an unregistered empty directory: {relative}"
                        )));
                    }
                }
                FileType::RegularFile if !self.exact && name.ends_with(".pyc") => {}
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
                        || (self.exact && opened.st_nlink != 1)
                    {
                        return Err(reject(format!("file changed while opening: {relative}")));
                    }
                    let mut bytes = Vec::new();
                    std::fs::File::from(fd)
                        .take((MAX_FILE_BYTES + 1) as u64)
                        .read_to_end(&mut bytes)
                        .map_err(TreeError::Io)?;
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
        Ok(())
    }
}
