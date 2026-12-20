//! In-memory Skillstore archives and content identity.
//!
//! These functions never write or execute package files. Metadata/frontmatter
//! validation is separate. Tree digests, not compressed bytes, identify content.

use flate2::{read::GzDecoder, Compression, GzBuilder};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, error::Error, fmt, io::Read};

pub const MAX_FILES: usize = 500;
pub const MAX_FILE_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: usize = 20 * 1024 * 1024;
// Count metadata and padding too, outside the Python file-data limits. This
// additional reader ceiling bounds memory and leaves room for TAR extensions.
const MAX_TAR_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub content: Vec<u8>,
    pub executable: bool,
}

pub type Tree = BTreeMap<String, File>;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ManifestEntry {
    pub sha256: String,
    pub mode: String,
    pub size: usize,
}

#[derive(Debug)]
pub struct PackageError(String);

impl fmt::Display for PackageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for PackageError {}

fn unreadable(error: std::io::Error) -> PackageError {
    PackageError(format!("unreadable package archive: {error}"))
}

pub(crate) fn path_check(path: &str) -> Result<(), PackageError> {
    if path.is_empty()
        || path.contains('\\')
        || path.chars().any(|c| c < ' ')
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(PackageError(format!("unsafe path in package: {path:?}")));
    }
    Ok(())
}

pub fn manifest(files: &Tree) -> BTreeMap<String, ManifestEntry> {
    files
        .iter()
        .map(|(path, file)| {
            (
                path.clone(),
                ManifestEntry {
                    sha256: format!("{:x}", Sha256::digest(&file.content)),
                    mode: if file.executable { "755" } else { "644" }.into(),
                    size: file.content.len(),
                },
            )
        })
        .collect()
}

pub fn tree_digest(files: &Tree) -> String {
    let mut digest = Sha256::new();
    for (path, entry) in manifest(files) {
        digest.update(format!("{} {} {path}\n", entry.mode, entry.sha256));
    }
    format!("sha256:{:x}", digest.finalize())
}

pub fn verify_digest(files: &Tree, expected: &str, what: &str) -> Result<(), PackageError> {
    let actual = tree_digest(files);
    if actual != expected {
        return Err(PackageError(format!(
            "digest mismatch for {what}: recorded {expected}, actual {actual}; content was altered or corrupted"
        )));
    }
    Ok(())
}

pub(crate) fn canonical_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    })
}

/// Encode sorted, zero-metadata regular files. Compression implementation and
/// TAR extension encoding need not be byte-identical to Python's pack().
pub fn pack(files: &Tree) -> Result<Vec<u8>, PackageError> {
    let gzip = GzBuilder::new()
        .mtime(0)
        .operating_system(255)
        .write(Vec::new(), Compression::best());
    let mut archive = tar::Builder::new(gzip);
    let mut total = 0;
    if files.len() > MAX_FILES {
        return Err(PackageError("archive exceeds package size limits".into()));
    }
    for (path, file) in files {
        path_check(path)?;
        total += file.content.len();
        if file.content.len() > MAX_FILE_BYTES || total > MAX_TOTAL_BYTES {
            return Err(PackageError("archive exceeds package size limits".into()));
        }
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(file.content.len() as u64);
        header.set_mode(if file.executable { 0o755 } else { 0o644 });
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        archive
            .append_data(&mut header, path, file.content.as_slice())
            .map_err(unreadable)?;
    }
    archive
        .into_inner()
        .map_err(unreadable)?
        .finish()
        .map_err(unreadable)
}

/// Decode to owned bytes without extracting anything to the filesystem.
pub fn unpack(data: &[u8]) -> Result<Tree, PackageError> {
    Ok(unpack_ordered(data)?.0)
}

pub(crate) fn unpack_ordered(data: &[u8]) -> Result<(Tree, Vec<String>), PackageError> {
    let mut raw = Vec::new();
    GzDecoder::new(data)
        .take(MAX_TAR_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(unreadable)?;
    if raw.len() > MAX_TAR_BYTES {
        return Err(PackageError("archive exceeds package size limits".into()));
    }
    if raw.len() < 512 || raw.len() % 512 != 0 {
        return Err(PackageError(
            "unreadable package archive: invalid TAR length".into(),
        ));
    }
    let mut files = Tree::new();
    let mut order = Vec::new();
    let mut total = 0usize;
    let mut archive = tar::Archive::new(raw.as_slice());
    for entry in archive.entries().map_err(unreadable)? {
        let mut entry = entry.map_err(unreadable)?;
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            continue;
        }
        let bytes = entry.path_bytes();
        let name = std::str::from_utf8(&bytes)
            .map_err(|_| PackageError("unreadable package archive: non-UTF-8 path".into()))?;
        if !kind.is_file() {
            return Err(PackageError(format!(
                "archive entry is not a regular file: {name}"
            )));
        }
        let path = name.strip_prefix("./").unwrap_or(name).to_owned();
        path_check(&path)?;
        if files.contains_key(&path) {
            return Err(PackageError(format!("duplicate archive entry: {path}")));
        }
        let size = entry.size();
        if size > MAX_FILE_BYTES as u64
            || total + size as usize > MAX_TOTAL_BYTES
            || files.len() >= MAX_FILES
        {
            return Err(PackageError("archive exceeds package size limits".into()));
        }
        let executable = entry.header().mode().map_err(unreadable)? & 0o111 != 0;
        let mut content = Vec::with_capacity(size as usize);
        entry.read_to_end(&mut content).map_err(unreadable)?;
        if content.len() as u64 != size {
            return Err(PackageError(
                "unreadable package archive: truncated file".into(),
            ));
        }
        total += content.len();
        order.push(path.clone());
        files.insert(
            path,
            File {
                content,
                executable,
            },
        );
    }
    Ok((files, order))
}

#[cfg(test)]
mod tests {
    use super::*;

    // CPython pack() output from exact Skillstore main a4a19a2a on a plain
    // SKILL.md and an inert executable-marked supporting file. Never executed.
    const PYTHON_ARCHIVE: &str = "1f8b08000000000002ffedd3cf0a82301cc0f19d7d0aa3b33a451bf404451e829ec074e1c834fc033d7eea212ae8a8507d3f97dfd806bbec7bd86de3d8bd646242b2b70ac371f6dea794ea693dee2b3f0c842dc50cbaa64deafe49f19f1cc7b1cae4a2d7f6c9dcdaaed656a69bb436d7d654e5dade1789291f47c3e58d2e8acab5047ec2d1945e9aebf4ec36f994fdab28fadcbfaf5efbf7a51f28fa9fc372e10d5fa0c9adb6ee34590300000000000000000000007c9b3b6849cba400280000";
    const PYTHON_DIGEST: &str =
        "sha256:388d78667c2cf1ee68db9423b6d91caa511cbc9e2e936d144debbf53538d36f1";

    #[test]
    fn python_archive_matches_portable_tree_and_digest() {
        let data: Vec<u8> = PYTHON_ARCHIVE
            .as_bytes()
            .chunks_exact(2)
            .map(|b| u8::from_str_radix(std::str::from_utf8(b).unwrap(), 16).unwrap())
            .collect();
        let files = unpack(&data).unwrap();
        assert_eq!(
            files["SKILL.md"].content,
            b"---\nname: fixture\ndescription: Plain fixture\n---\nHello.\n"
        );
        assert!(!files["SKILL.md"].executable);
        assert_eq!(files["bin/check.sh"].content, b"#!/bin/sh\ntrue\n");
        assert!(files["bin/check.sh"].executable);
        assert_eq!(manifest(&files)["bin/check.sh"].mode, "755");
        assert_eq!(tree_digest(&files), PYTHON_DIGEST);
        verify_digest(&files, PYTHON_DIGEST, "fixture").unwrap();
        let encoded = pack(&files).unwrap();
        assert_eq!(encoded, pack(&files).unwrap());
        assert_eq!(unpack(&encoded).unwrap(), files);
    }

    #[test]
    fn unreadable_input_reports_archive_error() {
        assert!(unpack(b"not an archive")
            .unwrap_err()
            .to_string()
            .starts_with("unreadable package archive"));
    }
}
