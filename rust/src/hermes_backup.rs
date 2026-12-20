//! Native, filesystem-independent codec for Python-compatible Hermes skills backups.
//! Only the profile's skills subtree may be supplied by the caller. This module
//! never opens a user path or extracts into a live profile.
use flate2::{read::MultiGzDecoder, write::GzEncoder, Compression};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{self, Read, Seek, SeekFrom, Write},
};
use tar::{Archive, Builder, EntryType, Header};

const MAX_FILES: usize = 10_000;
const MAX_ENTRIES: usize = 20_000;
const MAX_DEPTH: usize = 32;
const MAX_FILE: u64 = 64 * 1024 * 1024;
const MAX_TOTAL: u64 = 512 * 1024 * 1024;
const MAX_ARCHIVE: u64 = MAX_TOTAL + 64 * 1024 * 1024;
const BLOCK: u64 = 512;
const MAX_EXPANDED: u64 = MAX_TOTAL + (MAX_ENTRIES as u64) * 16 * 1024 + 2 * BLOCK;

#[derive(Clone, Debug)]
pub struct Member {
    pub name: String,
    pub directory: bool,
    pub offset: u64,
    pub size: u64,
    pub mode: u32,
}
#[derive(Debug)]
pub struct Inventory {
    pub sha256: String,
    pub files: usize,
    pub members: Vec<Member>,
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn clean_name(name: &str, directory: bool) -> io::Result<String> {
    let name = if directory {
        name.strip_suffix('/').unwrap_or(name)
    } else {
        name
    };
    let mut parts = name.split('/');
    if parts.next() != Some("skills")
        || name
            .chars()
            .any(|c| c == '\\' || c == ':' || c.is_control())
        || name.len() > 4096
        || name.starts_with("skills/.skillstore/")
        || name == "skills/.skillstore"
    {
        return Err(invalid("archive contains an invalid skills path"));
    }
    if parts
        .enumerate()
        .any(|(i, part)| i >= MAX_DEPTH || matches!(part, "" | "." | ".."))
    {
        return Err(invalid("archive contains an invalid skills path"));
    }
    Ok(name.to_owned())
}

#[derive(Default)]
struct Budget {
    files: usize,
    bytes: u64,
    entries: BTreeMap<String, bool>,
}
impl Budget {
    fn record(&mut self, name: &str, directory: bool, size: u64) -> io::Result<()> {
        if self.entries.len() >= MAX_ENTRIES
            || self.entries.insert(name.to_owned(), directory).is_some()
        {
            return Err(invalid("archive contains duplicate or too many entries"));
        }
        if directory {
            if size != 0 {
                return Err(invalid("archive directory contains data"));
            }
        } else {
            self.files += 1;
            self.bytes = self
                .bytes
                .checked_add(size)
                .ok_or_else(|| invalid("archive is too large"))?;
            if size > MAX_FILE || self.files > MAX_FILES || self.bytes > MAX_TOTAL {
                return Err(invalid("archive contains too many or oversized files"));
            }
        }
        Ok(())
    }

    fn check_tree(&self) -> io::Result<()> {
        if self.entries.get("skills") != Some(&true) {
            return Err(invalid("archive must contain a skills directory"));
        }
        for name in self.entries.keys() {
            if let Some((parent, _)) = name.rsplit_once('/') {
                if self.entries.get(parent) != Some(&true) {
                    return Err(invalid("archive member is missing its parent directory"));
                }
            }
        }
        Ok(())
    }
}

fn hash(source: &mut impl Read) -> io::Result<String> {
    let mut digest = Sha256::new();
    let mut limited = source.take(MAX_ARCHIVE + 1);
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let size = limited.read(&mut buffer)?;
        if size == 0 {
            break;
        }
        digest.update(&buffer[..size]);
    }
    if limited.limit() == 0 {
        return Err(invalid("compressed skills archive is too large"));
    }
    Ok(format!("{:x}", digest.finalize()))
}

/// Verify compressed bytes, expand into new empty scratch storage, and inventory
/// all entries. No returned member or offset is usable until all validation passes.
/// The caller must supply an immutable or owner-private snapshot of the source.
pub fn inspect(
    source: &mut (impl Read + Seek),
    expanded: &mut (impl Read + Write + Seek),
    expected_sha256: &str,
) -> io::Result<Inventory> {
    if expected_sha256.len() != 64 || !expected_sha256.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(invalid("expected a SHA-256 digest"));
    }
    source.seek(SeekFrom::Start(0))?;
    let sha256 = hash(source)?;
    if !sha256.eq_ignore_ascii_case(expected_sha256) {
        return Err(invalid("skills archive digest does not match"));
    }
    if expanded.seek(SeekFrom::End(0))? != 0 {
        return Err(invalid("expanded archive scratch must be empty"));
    }
    source.seek(SeekFrom::Start(0))?;
    let mut gzip = MultiGzDecoder::new(source).take(MAX_EXPANDED + 1);
    let size = io::copy(&mut gzip, expanded)?;
    if size > MAX_EXPANDED {
        return Err(invalid("expanded skills archive is too large"));
    }
    expanded.seek(SeekFrom::Start(0))?;
    let mut budget = Budget::default();
    let mut members = Vec::new();
    let mut end = 0;
    {
        let mut archive = Archive::new(&mut *expanded);
        for entry in archive.entries()? {
            let mut entry = entry?;
            if let Some(extensions) = entry.pax_extensions()? {
                for extension in extensions {
                    let extension = extension?;
                    if extension.key_bytes().starts_with(b"GNU.sparse.") {
                        return Err(invalid("sparse skills archive members are not supported"));
                    }
                }
            }
            let kind = entry.header().entry_type();
            let directory = kind == EntryType::Directory;
            if !directory && kind != EntryType::Regular {
                return Err(invalid(
                    "archive may contain only ordinary files and directories",
                ));
            }
            let path = entry.path_bytes();
            let name = clean_name(
                std::str::from_utf8(&path).map_err(|_| invalid("archive path is not UTF-8"))?,
                directory,
            )?;
            let bytes = entry.size();
            budget.record(&name, directory, bytes)?;
            let offset = entry.raw_file_position();
            end = offset
                .checked_add(bytes.div_ceil(BLOCK) * BLOCK)
                .filter(|end| *end <= size)
                .ok_or_else(|| invalid("archive member is truncated"))?;
            let count = io::copy(&mut entry, &mut io::sink())?;
            if count != bytes {
                return Err(invalid("archive member is truncated"));
            }
            members.push(Member {
                name,
                directory,
                offset,
                size: bytes,
                mode: entry.header().mode()? & 0o777,
            });
        }
    }
    budget.check_tree()?;
    if size - end < 2 * BLOCK || size % BLOCK != 0 {
        return Err(invalid("archive lacks a complete tar end marker"));
    }
    expanded.seek(SeekFrom::Start(end))?;
    let mut buffer = [0u8; 8192];
    loop {
        let count = expanded.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        if buffer[..count].iter().any(|&byte| byte != 0) {
            return Err(invalid("archive has unexpected data after its tar members"));
        }
    }
    Ok(Inventory {
        sha256,
        files: budget.files,
        members,
    })
}

/// Compress already-vetted entries into a caller-owned staging output.
/// Never pass files from anywhere except the descriptor-opened skills subtree.
pub struct Encoder<W: Write> {
    tar: Builder<GzEncoder<W>>,
    budget: Budget,
}
impl<W: Write> Encoder<W> {
    pub fn new(output: W) -> Self {
        Self {
            tar: Builder::new(GzEncoder::new(output, Compression::default())),
            budget: Budget::default(),
        }
    }
    pub fn add_directory(&mut self, name: &str) -> io::Result<()> {
        self.add_directory_with_mode(name, 0o700)
    }
    pub(crate) fn add_directory_with_mode(&mut self, name: &str, mode: u32) -> io::Result<()> {
        self.add(name, true, mode, 0, io::empty())
    }
    pub fn add_file(&mut self, name: &str, bytes: u64, data: impl Read) -> io::Result<()> {
        self.add_file_with_mode(name, bytes, 0o600, data)
    }
    pub(crate) fn add_file_with_mode(
        &mut self,
        name: &str,
        bytes: u64,
        mode: u32,
        data: impl Read,
    ) -> io::Result<()> {
        self.add(name, false, mode, bytes, data)
    }
    fn add(
        &mut self,
        name: &str,
        directory: bool,
        mode: u32,
        bytes: u64,
        data: impl Read,
    ) -> io::Result<()> {
        let name = clean_name(name, directory)?;
        self.budget.record(&name, directory, bytes)?;
        let mut header = Header::new_gnu();
        header.set_entry_type(if directory {
            EntryType::Directory
        } else {
            EntryType::Regular
        });
        header.set_mode(mode);
        header.set_size(bytes);
        // Fail short reads rather than completing an archive whose header lies about size.
        let mut data = data.take(bytes);
        self.tar.append_data(&mut header, name, &mut data)?;
        if data.limit() != 0 {
            return Err(invalid("skills source changed while reading"));
        }
        Ok(())
    }
    pub fn finish(self) -> io::Result<W> {
        self.budget.check_tree()?;
        self.tar.into_inner()?.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn archive_roundtrip_and_checksum() {
        let mut encoder = Encoder::new(Vec::new());
        encoder.add_directory("skills").unwrap();
        encoder.add_directory("skills/sample").unwrap();
        encoder
            .add_file("skills/sample/SKILL.md", 5, &b"hello"[..])
            .unwrap();
        let mut source = Cursor::new(encoder.finish().unwrap());
        let digest = hash(&mut source).unwrap();
        let mut expanded = Cursor::new(Vec::new());
        let contents = inspect(&mut source, &mut expanded, &digest).unwrap();
        assert_eq!(contents.files, 1);
        let member = &contents.members[2];
        assert_eq!(member.name, "skills/sample/SKILL.md");
        expanded.seek(SeekFrom::Start(member.offset)).unwrap();
        let mut bytes = [0; 5];
        expanded.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"hello");
        assert!(inspect(&mut source, &mut Cursor::new(Vec::new()), &"0".repeat(64)).is_err());
    }

    #[test]
    fn encoding_refuses_outside_paths_and_missing_directories() {
        let mut encoder = Encoder::new(Vec::new());
        encoder.add_directory("skills").unwrap();
        assert!(encoder.add_directory("skills/../settings").is_err());
        assert!(encoder.add_directory("skills/.skillstore").is_err());
        assert!(encoder.add_directory("not-skills").is_err());
        encoder
            .add_file("skills/missing/SKILL.md", 0, io::empty())
            .unwrap();
        assert!(encoder.finish().is_err());
    }
}

#[cfg(test)]
#[test]
fn imports_an_actual_python_tarfile_backup() {
    use std::io::Cursor;
    // Produced by Python tarfile.PAX_FORMAT and gzip.compress(mtime=0).
    let hex = "1f8b0800000000000203edd23d0e82401040e1a939051758195685c41b18e83c01899810c1828584e3bba0951a2bf127beaf99cd345bbc71c7aaae5d2473522f559da6decf07efd42e5712aee50d7ad715adff52fe93bbf43f5443d7b765f41dfd637f0096fe1fe8bfcbb679be68f62fef9f3ceb6f939bfe361efb2bfd67678c094e45536ec2eb0904e346000000000000000000000000f023ce808cd35a00280000";
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect::<Vec<_>>();
    let mut source = Cursor::new(bytes);
    let mut expanded = Cursor::new(Vec::new());
    let result = inspect(
        &mut source,
        &mut expanded,
        "f43bd740e9090a0140e82d1638ea1b7da92de736d0cbbccd273311856df33a12",
    )
    .unwrap();
    let member = result
        .members
        .iter()
        .find(|m| m.name == "skills/fixture/SKILL.md")
        .unwrap();
    assert_eq!(result.files, 1);
    expanded.seek(SeekFrom::Start(member.offset)).unwrap();
    let mut text = String::new();
    expanded
        .take(member.size)
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "---\nname: fixture\n---\n");
}
