//! Operator-selected, read-only package staging for opt-in MCP contribution.
use rustix::fs::{fstat, open, openat, statat, AtFlags, Dir, FileType, Mode, OFlags, Stat};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
};

const MAX_DEPTH: usize = 32;
const MAX_ENTRIES: usize = 2_000;
const MAX_FILES: usize = 500;
const MAX_FILE: u64 = 5 * 1024 * 1024;
const MAX_TOTAL: u64 = 20 * 1024 * 1024;
pub type SourceFiles = BTreeMap<String, (Vec<u8>, bool)>;
type Identity = (u64, u64);
#[derive(Clone, PartialEq, Eq)]
enum Record {
    Directory(Identity),
    File(Identity, u32, u64, i64, i64, i64, i64, i64),
}
type Records = BTreeMap<String, Record>;

fn usage(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn parts(value: &str, absolute: bool) -> io::Result<Vec<&str>> {
    let text = if absolute {
        value
            .strip_prefix('/')
            .ok_or_else(|| usage("expected a canonical absolute source root"))?
    } else {
        value
    };
    let parts = text.split('/').collect::<Vec<_>>();
    let disallowed = value.contains('\\')
        || value.chars().any(|c| (c as u32) < 32)
        || parts.iter().any(|p| matches!(*p, "" | "." | ".."))
        || !absolute && (parts.len() > MAX_DEPTH || parts.iter().any(|p| p.starts_with('.')));
    if disallowed {
        return Err(usage(if absolute {
            "expected a canonical absolute source root"
        } else {
            "expected a visible relative package directory below the configured source root"
        }));
    }
    Ok(parts)
}

fn id(st: &Stat) -> Identity {
    (st.st_dev as u64, st.st_ino as u64)
}
fn full(st: &Stat) -> Record {
    Record::File(
        id(st),
        st.st_mode as u32,
        st.st_nlink as u64,
        st.st_size as i64,
        st.st_mtime as i64,
        st.st_mtime_nsec as i64,
        st.st_ctime as i64,
        st.st_ctime_nsec as i64,
    )
}

fn open_directory(parts: &[&str]) -> io::Result<(File, Vec<Identity>)> {
    let report =
        |_| invalid("source directory is unavailable or contains an unsafe path component");
    let mut fd = File::from(open("/", flags(), Mode::empty()).map_err(report)?);
    let mut chain = vec![id(&fstat(&fd).map_err(report)?)];
    for part in parts {
        fd = File::from(openat(&fd, *part, flags(), Mode::empty()).map_err(report)?);
        chain.push(id(&fstat(&fd).map_err(report)?));
    }
    Ok((fd, chain))
}

pub struct ContributionSource {
    root: String,
    chain: Vec<Identity>,
    peer_roots: Vec<(String, Vec<Identity>)>,
}
impl ContributionSource {
    /// The opt-in staging root and peer roots must be pre-existing directories.
    /// Check both filesystem identities and path spelling, without following symlinks.
    pub fn new(root: &str, disjoint_with: &[&str]) -> io::Result<Self> {
        let root_parts = parts(root, true)?;
        let (_, chain) = open_directory(&root_parts)?;
        let mut peer_roots = Vec::new();
        for peer in disjoint_with {
            let peer_parts = parts(peer, true)?;
            let (_, other) = open_directory(&peer_parts)?;
            if root_parts.starts_with(&peer_parts)
                || peer_parts.starts_with(&root_parts)
                || chain.contains(other.last().unwrap())
                || other.contains(chain.last().unwrap())
            {
                return Err(usage(
                    "contribution source and protected directories must not overlap",
                ));
            }
            peer_roots.push(((*peer).to_owned(), other));
        }
        Ok(Self {
            root: root.to_owned(),
            chain,
            peer_roots,
        })
    }

    pub fn read_package(&self, relative: &str) -> io::Result<SourceFiles> {
        let mut path = parts(&self.root, true)?;
        path.extend(parts(relative, false)?);
        self.check_boundaries()?;
        let (fd, chain) = open_directory(&path)?;
        if !chain.starts_with(&self.chain) {
            return Err(invalid("configured source root changed; restart MCP"));
        }
        let mut first = Scan::default();
        first.walk(&fd, "", true)?;
        let (fd, final_chain) = open_directory(&path)?;
        if chain != final_chain {
            return Err(invalid("source path changed while reading package"));
        }
        let mut second = Scan::default();
        second.walk(&fd, "", false)?;
        self.check_boundaries()?;
        if second.records != first.records {
            return Err(invalid("source package inventory changed"));
        }
        Ok(first.files)
    }

    fn check_boundaries(&self) -> io::Result<()> {
        for (peer, expected) in &self.peer_roots {
            let (_, actual) = open_directory(&parts(peer, true)?)?;
            if &actual != expected {
                return Err(invalid("protected directory changed; restart MCP"));
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Scan {
    records: Records,
    files: SourceFiles,
    used: u64,
}
impl Scan {
    fn walk(&mut self, fd: &File, prefix: &str, read: bool) -> io::Result<()> {
        for entry in Dir::read_from(fd)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .to_str()
                .map_err(|_| invalid("source filename is not UTF-8"))?;
            if matches!(name, "." | "..") {
                continue;
            }
            let path = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            if self.records.len() >= MAX_ENTRIES || parts(&path, false).is_err() {
                return Err(invalid(
                    "source package exceeds directory limits or contains a hidden path",
                ));
            }
            let before = statat(fd, name, AtFlags::SYMLINK_NOFOLLOW)?;
            match FileType::from_raw_mode(before.st_mode) {
                FileType::Directory => {
                    let child = File::from(openat(fd, name, flags(), Mode::empty())?);
                    let expected = id(&before);
                    if expected != id(&fstat(&child)?) {
                        return Err(invalid("source directory changed"));
                    }
                    self.records
                        .insert(path.clone(), Record::Directory(expected));
                    self.walk(&child, &path, read)?;
                }
                FileType::RegularFile if before.st_nlink == 1 => {
                    let expected = full(&before);
                    if read {
                        let size = u64::try_from(before.st_size)
                            .map_err(|_| invalid("invalid source length"))?;
                        if self.files.len() >= MAX_FILES
                            || size > MAX_FILE.min(MAX_TOTAL - self.used)
                        {
                            return Err(invalid("source package exceeds size limits"));
                        }
                        let file = File::from(openat(
                            fd,
                            name,
                            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                            Mode::empty(),
                        )?);
                        if expected != full(&fstat(&file)?) {
                            return Err(invalid("source file changed"));
                        }
                        let mut bytes = Vec::with_capacity(size as usize);
                        (&file).take(size + 1).read_to_end(&mut bytes)?;
                        if bytes.len() as u64 != size || expected != full(&fstat(&file)?) {
                            return Err(invalid("source file changed"));
                        }
                        self.used += size;
                        self.files
                            .insert(path.clone(), (bytes, before.st_mode & 0o111 != 0));
                    }
                    self.records.insert(path, expected);
                }
                _ => {
                    return Err(invalid(
                        "unsupported source file; use ordinary single-link files only",
                    ))
                }
            }
        }
        Ok(())
    }
}

/// Validate provenance without dereferencing it or contacting a provider.
pub fn validate_provenance(uri: &str, revision: &str) -> io::Result<()> {
    let illegal = |s: &str| s.chars().any(|c| c.is_whitespace() || (c as u32) < 32);
    let authority = uri
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("");
    let parsed = reqwest::Url::parse(uri).ok();
    if uri.len() > 4096
        || authority.is_empty()
        || authority.contains('@')
        || uri.contains('\\')
        || uri.contains('?')
        || uri.contains('#')
        || illegal(uri)
        || !parsed.is_some_and(|url| url.scheme() == "https" && url.host_str().is_some())
    {
        return Err(usage(
            "source_uri must be an HTTPS URL without credentials, query or fragment",
        ));
    }
    if revision.is_empty() || revision.len() > 4096 || illegal(revision) {
        return Err(usage("provide an immutable source revision"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn reads_staged_exact_bytes_and_executable_state() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("stage");
        let peer = tmp.path().join("private");
        let item = staging.join("candidate");
        fs::create_dir_all(&item).unwrap();
        fs::create_dir(&peer).unwrap();
        let file = item.join("run.sh");
        fs::write(&file, b"#!/bin/sh\r\nprintf 'hi'\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
        let root = staging.to_str().unwrap();
        let source = ContributionSource::new(root, &[peer.to_str().unwrap()]).unwrap();
        assert_eq!(
            source.read_package("candidate").unwrap()["run.sh"],
            (b"#!/bin/sh\r\nprintf 'hi'\n".to_vec(), true)
        );
        assert!(ContributionSource::new(root, &[item.to_str().unwrap()]).is_err());
        assert!(source.read_package("../private").is_err());
        fs::hard_link(&file, item.join("copy")).unwrap();
        assert!(source.read_package("candidate").is_err());
    }

    #[test]
    fn verifies_provenance_shape_without_network() {
        assert!(validate_provenance("https://example.org/tools", "refs/tags/v1.0.0").is_ok());
        assert!(validate_provenance("https://operator@example.org/tools", "abc").is_err());
        assert!(validate_provenance("https://example.org/tools?", "abc").is_err());
        assert!(validate_provenance("https://example.org/tools", "two words").is_err());
    }
}
