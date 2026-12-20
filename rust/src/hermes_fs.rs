//! Descriptor-based wrappers around the portable Hermes archive codec.
use crate::hermes_backup::{inspect, Encoder, Inventory};
use crate::platform::{rename_noreplace, FlockGuard};
use rustix::fs::{
    fchmod, fstat, mkdirat, open, openat, statat, unlinkat, AtFlags, Dir, FileType, FlockOperation,
    Mode, OFlags, Stat,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    cmp::Reverse,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
    time::{Duration, Instant},
};

const PRIVATE_FILE: Mode = Mode::RUSR.union(Mode::WUSR);
const PRIVATE_DIRECTORY: Mode = PRIVATE_FILE.union(Mode::XUSR);
const AUTO_BACKUP_TAG: &str = "auto-backup";
const AUTO_ARCHIVE_PREFIX: &str = "hermes-auto-";
const AUTO_ARCHIVE_SUFFIX: &str = ".tar.gz";
const AUTO_COMPARE_TIME: Duration = Duration::from_secs(15);
const AUTO_PARTIAL_PREFIX: &[u8] = b".skillstore-auto-backup-";
const MAX_AUTO_PARTIALS: usize = 3;
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn validate(path: &str) -> io::Result<()> {
    if !path.starts_with('/')
        || path[1..]
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(invalid("choose a canonical absolute path"));
    }
    Ok(())
}

fn directory(path: &str) -> io::Result<File> {
    validate(path)?;
    let mut fd = File::from(open("/", dir_flags(), Mode::empty())?);
    for component in path[1..].split('/') {
        fd = subdir(&fd, component)?;
    }
    Ok(fd)
}

fn subdir(fd: &File, name: &str) -> io::Result<File> {
    Ok(File::from(openat(fd, name, dir_flags(), Mode::empty())?))
}

fn private_directory(fd: &File) -> io::Result<()> {
    let m = fstat(fd)?;
    if m.st_uid != rustix::process::geteuid().as_raw() || m.st_mode & 0o077 != 0 {
        return Err(invalid(
            "output parent must be an operator-owned private directory",
        ));
    }
    Ok(())
}

fn named_parent(path: &str) -> io::Result<(&str, &str, File)> {
    validate(path)?;
    let (parent, leaf) = path.rsplit_once('/').unwrap();
    Ok((parent, leaf, directory(parent)?))
}

fn nonce(tag: &str) -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| io::Error::other("secure random source unavailable"))?;
    let suffix = bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .concat();
    Ok(format!(".skillstore-{tag}-{suffix}.partial"))
}

fn new_file(parent: &File, leaf: &str) -> io::Result<File> {
    Ok(File::from(openat(
        parent,
        leaf,
        OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        PRIVATE_FILE,
    )?))
}

fn stamp(st: rustix::fs::Stat) -> impl Eq {
    (
        st.st_dev,
        st.st_ino,
        st.st_mode,
        st.st_nlink,
        st.st_size,
        st.st_mtime,
        st.st_mtime_nsec,
        st.st_ctime,
        st.st_ctime_nsec,
    )
}

fn same_directory(path: &str, fd: &File) -> io::Result<()> {
    let (before, after) = (fstat(fd)?, fstat(directory(path)?)?);
    if (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino) {
        return Err(invalid("directory changed during operation"));
    }
    Ok(())
}

fn add_tree(
    source: &File,
    prefix: &str,
    depth: usize,
    encoder: &mut Encoder<&mut File>,
    files: &mut usize,
    automatic: bool,
) -> io::Result<()> {
    if depth > 32 {
        return Err(invalid("skills tree exceeds its depth limit"));
    }
    let original = stamp(fstat(source)?);
    let mut names = Vec::new();
    for entry in Dir::read_from(source)? {
        let entry = entry?;
        let raw_name = entry.file_name().to_bytes();
        if matches!(raw_name, b"." | b"..")
            || depth == 0 && (raw_name == b".skillstore" || automatic && raw_name.starts_with(b"."))
        {
            continue;
        }
        let name = entry
            .file_name()
            .to_str()
            .map_err(|_| invalid("skill filename is not UTF-8"))?;
        if names.len() >= 20_000 {
            return Err(invalid("skills directory contains too many entries"));
        }
        names.push(name.to_owned());
    }
    names.sort();
    for name in names {
        let entry_path = format!("{prefix}/{name}");
        let before = statat(source, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        match FileType::from_raw_mode(before.st_mode) {
            FileType::Directory => {
                let child = subdir(source, &name)?;
                if stamp(before) != stamp(fstat(&child)?) {
                    return Err(invalid("skills directory changed during backup"));
                }
                let mode = if automatic {
                    before.st_mode & 0o777
                } else {
                    0o700
                };
                encoder.add_directory_with_mode(&entry_path, mode.into())?;
                add_tree(&child, &entry_path, depth + 1, encoder, files, automatic)?;
                if stamp(before) != stamp(statat(source, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?)
                {
                    return Err(invalid("skills directory changed during backup"));
                }
            }
            FileType::RegularFile if before.st_nlink == 1 => {
                let file = File::from(openat(
                    source,
                    name.as_str(),
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                )?);
                let size = u64::try_from(before.st_size)
                    .map_err(|_| invalid("invalid skills file length"))?;
                let expected = stamp(before);
                if expected != stamp(fstat(&file)?) {
                    return Err(invalid("skills file changed during backup"));
                }
                let mode = if automatic {
                    before.st_mode & 0o777
                } else if before.st_mode & 0o111 != 0 {
                    0o700
                } else {
                    0o600
                };
                encoder.add_file_with_mode(&entry_path, size, mode.into(), &file)?;
                if expected != stamp(fstat(&file)?)
                    || expected != stamp(statat(source, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?)
                {
                    return Err(invalid("skills file changed during backup"));
                }
                *files += 1;
            }
            _ => {
                return Err(invalid(
                    "skills backup accepts only directories and ordinary single-link files",
                ));
            }
        }
    }
    if stamp(fstat(source)?) != original {
        return Err(invalid("skills directory changed during backup"));
    }
    Ok(())
}

fn sha256(file: &mut File) -> io::Result<String> {
    file.seek(SeekFrom::Start(0))?;
    let mut digest = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buf)?;
        if count == 0 {
            break;
        }
        digest.update(&buf[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

pub fn backup_hermes(profile_root: &str, output: &str) -> io::Result<Value> {
    validate(profile_root)?;
    validate(output)?;
    if Path::new(output).starts_with(profile_root) {
        return Err(invalid("output must not be within the Hermes profile"));
    }
    let (parent, leaf) = output.rsplit_once('/').unwrap();
    archive_skills(&format!("{profile_root}/skills"), parent, |_| {
        leaf.to_owned()
    })
}

pub fn backup_hermes_if_changed(profile_root: &str, destination: &str) -> io::Result<Value> {
    let deadline = Instant::now() + AUTO_COMPARE_TIME;
    validate(profile_root)?;
    validate(destination)?;
    if Path::new(destination).starts_with(profile_root) {
        return Err(invalid("output must not be within the Hermes profile"));
    }
    write_archive(
        &format!("{profile_root}/skills"),
        destination,
        |digest| format!("{AUTO_ARCHIVE_PREFIX}{digest}{AUTO_ARCHIVE_SUFFIX}"),
        Some(deadline),
    )
}

pub fn archive_skills(
    skills_root: &str,
    destination: &str,
    filename_for_digest: impl FnOnce(&str) -> String,
) -> io::Result<Value> {
    write_archive(skills_root, destination, filename_for_digest, None)
}

fn write_archive(
    skills_root: &str,
    destination: &str,
    filename_for_digest: impl FnOnce(&str) -> String,
    comparison_deadline: Option<Instant>,
) -> io::Result<Value> {
    let automatic = comparison_deadline.is_some();
    let skills = directory(skills_root)?;
    let parent = directory(destination)?;
    if Path::new(destination).starts_with(skills_root) {
        return Err(invalid("output must not be within the skills directory"));
    }
    private_directory(&parent)?;
    let _lock = automatic
        .then(|| FlockGuard::acquire(&parent, FlockOperation::LockExclusive))
        .transpose()?;
    if automatic {
        same_directory(destination, &parent)?;
        private_directory(&parent)?;
        check_retained_auto_partials(&parent)?;
    }
    let partial = nonce(if automatic { AUTO_BACKUP_TAG } else { "backup" })?;
    let mut archive = new_file(&parent, &partial)?;
    let result = (|| {
        fchmod(&archive, PRIVATE_FILE)?;
        let initial = fstat(&archive)?;
        let mut encoder = Encoder::new(&mut archive);
        if automatic {
            encoder.add_directory_with_mode("skills", (fstat(&skills)?.st_mode & 0o777).into())?;
        } else {
            encoder.add_directory("skills")?;
        }
        let mut files = 0;
        add_tree(&skills, "skills", 0, &mut encoder, &mut files, automatic)?;
        encoder.finish()?;
        archive.sync_all()?;
        let written = fstat(&archive)?;
        let digest = sha256(&mut archive)?;
        let leaf = filename_for_digest(&digest);
        if matches!(leaf.as_str(), "" | "." | "..") || leaf.contains('/') {
            return Err(invalid("invalid archive output filename"));
        }
        same_directory(skills_root, &skills)?;
        same_directory(destination, &parent)?;
        private_directory(&parent)?;
        if stamp(written)
            != stamp(statat(
                &parent,
                partial.as_str(),
                AtFlags::SYMLINK_NOFOLLOW,
            )?)
            || !private_digest_file(&written)
        {
            return Err(invalid("backup staging file changed while archiving"));
        }
        let mut matching = if let Some(deadline) = comparison_deadline {
            let matching =
                find_auto_archive(&parent, &mut archive, &leaf, &written, &digest, deadline)?;
            same_directory(skills_root, &skills)?;
            same_directory(destination, &parent)?;
            private_directory(&parent)?;
            if stamp(written)
                != stamp(statat(
                    &parent,
                    partial.as_str(),
                    AtFlags::SYMLINK_NOFOLLOW,
                )?)
            {
                return Err(invalid("backup staging file changed while archiving"));
            }
            matching
        } else {
            None
        };
        if matching.is_none() {
            match rename_noreplace(&parent, partial.as_str(), &parent, leaf.as_str()) {
                Ok(()) => {}
                Err(rustix::io::Errno::EXIST) if automatic => {
                    let existing = verify_existing_auto_archive(&parent, &leaf, &written, &digest)?;
                    matching = Some((leaf.clone(), digest.clone(), existing));
                }
                Err(error) => return Err(error.into()),
            }
        }
        if let Some((leaf, digest, existing)) = matching {
            unlinkat(&parent, partial.as_str(), AtFlags::empty())?;
            parent.sync_all()?;
            same_directory(destination, &parent)?;
            private_directory(&parent)?;
            if stamp(existing) != stamp(statat(&parent, leaf.as_str(), AtFlags::SYMLINK_NOFOLLOW)?)
            {
                return Err(invalid("existing automatic backup changed while verifying"));
            }
            return Ok(json!({
                "archive": format!("{destination}/{leaf}"), "sha256": digest,
                "files": files, "created": false,
            }));
        }
        parent.sync_all()?;
        same_directory(destination, &parent)?;
        private_directory(&parent)?;
        let published = statat(&parent, leaf.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        if !private_digest_file(&published)
            || (published.st_dev, published.st_ino) != (initial.st_dev, initial.st_ino)
            || (
                published.st_size,
                published.st_mtime,
                published.st_mtime_nsec,
            ) != (written.st_size, written.st_mtime, written.st_mtime_nsec)
        {
            return Err(invalid("output changed while archiving"));
        }
        let mut receipt =
            json!({"archive": format!("{destination}/{leaf}"), "sha256": digest, "files": files});
        if automatic {
            receipt["created"] = Value::Bool(true);
        }
        Ok(receipt)
    })();
    if result.is_err() {
        let _ = unlinkat(&parent, partial.as_str(), AtFlags::empty());
    }
    result
}

fn check_retained_auto_partials(parent: &File) -> io::Result<()> {
    let mut count = 0;
    for entry in Dir::read_from(parent)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name.starts_with(AUTO_PARTIAL_PREFIX) && name.ends_with(b".partial") {
            count += 1;
            if count >= MAX_AUTO_PARTIALS {
                return Err(invalid(
                    "inspect retained automatic backup partials before retrying",
                ));
            }
        }
    }
    Ok(())
}

fn private_digest_file(entry: &Stat) -> bool {
    FileType::from_raw_mode(entry.st_mode) == FileType::RegularFile
        && entry.st_uid == rustix::process::geteuid().as_raw()
        && entry.st_nlink == 1
        && entry.st_mode & 0o7777 == 0o600
}

fn verify_existing_auto_archive(
    parent: &File,
    leaf: &str,
    written: &Stat,
    digest: &str,
) -> io::Result<Stat> {
    let verification_error = || invalid("existing automatic backup failed verification");
    let mut existing = open_archive(parent, leaf).map_err(|_| verification_error())?;
    let before = fstat(&existing)?;
    if !private_digest_file(&before)
        || before.st_size != written.st_size
        || sha256(&mut existing)? != digest
        || stamp(before) != stamp(fstat(&existing)?)
        || stamp(before) != stamp(statat(parent, leaf, AtFlags::SYMLINK_NOFOLLOW)?)
    {
        return Err(verification_error());
    }
    Ok(before)
}

fn open_scratch(parent: &File) -> io::Result<File> {
    let name = nonce("expanded")?;
    let file = new_file(parent, &name)?;
    unlinkat(parent, name.as_str(), AtFlags::empty())?;
    Ok(file)
}

fn automatic_archive_digest(name: &str) -> Option<&str> {
    let digest = name
        .strip_prefix(AUTO_ARCHIVE_PREFIX)?
        .strip_suffix(AUTO_ARCHIVE_SUFFIX)?;
    (digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then_some(digest)
}

fn find_auto_archive(
    parent: &File,
    staged: &mut File,
    leaf: &str,
    written: &Stat,
    digest: &str,
    deadline: Instant,
) -> io::Result<Option<(String, String, Stat)>> {
    match statat(parent, leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => {
            let existing = verify_existing_auto_archive(parent, leaf, written, digest)?;
            return Ok(Some((leaf.to_owned(), digest.to_owned(), existing)));
        }
        Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }
    match find_alternate_archive(parent, staged, digest, deadline) {
        // The staged compressed snapshot fits even when expanded scratch does not.
        Err(error) if error.kind() == io::ErrorKind::TimedOut => Ok(None),
        Err(error) if comparison_storage_exhausted(&error) => Ok(None),
        result => result,
    }
}

fn comparison_storage_exhausted(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(|code| {
        code == rustix::io::Errno::NOSPC.raw_os_error()
            || code == rustix::io::Errno::DQUOT.raw_os_error()
    })
}

fn find_alternate_archive(
    parent: &File,
    staged: &mut File,
    digest: &str,
    deadline: Instant,
) -> io::Result<Option<(String, String, Stat)>> {
    let mut alternatives = Vec::new();
    for entry in Dir::read_from(parent)? {
        check_comparison_time(deadline)?;
        let entry = entry?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if automatic_archive_digest(name).is_some() {
            let info = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if private_digest_file(&info) {
                alternatives.push((
                    Reverse((info.st_mtime, info.st_mtime_nsec)),
                    name.to_owned(),
                ));
            }
        }
    }
    if alternatives.is_empty() {
        return Ok(None);
    }
    // A recent alternate encoding is the common match after a backend switch.
    alternatives.sort_unstable();
    let mut new_tar = ComparisonFile(&mut open_scratch(parent)?, deadline);
    let mut new_members = inspect(&mut ComparisonFile(staged, deadline), &mut new_tar, digest)?;
    new_members.members.sort_by(|a, b| a.name.cmp(&b.name));
    let mut old_tar = ComparisonFile(&mut open_scratch(parent)?, deadline);
    for (_, name) in alternatives {
        check_comparison_time(deadline)?;
        let old_digest = automatic_archive_digest(&name).unwrap().to_owned();
        let mut old = open_archive(parent, &name)?;
        let before = fstat(&old)?;
        if !private_digest_file(&before) {
            continue;
        }
        old_tar.0.set_len(0)?;
        // Corrupt archives at other digests cannot be reused. The exact-digest
        // collision above keeps its existing fail-closed behavior.
        let mut old_members = match inspect(
            &mut ComparisonFile(&mut old, deadline),
            &mut old_tar,
            &old_digest,
        ) {
            Ok(members) => members,
            Err(error)
                if error.kind() == io::ErrorKind::TimedOut
                    || comparison_storage_exhausted(&error) =>
            {
                return Err(error);
            }
            Err(_) => continue,
        };
        old_members.members.sort_by(|a, b| a.name.cmp(&b.name));
        if same_snapshot(&new_members, &mut new_tar, &old_members, &mut old_tar)?
            && stamp(before) == stamp(fstat(&old)?)
            && stamp(before) == stamp(statat(parent, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?)
        {
            return Ok(Some((name, old_digest, before)));
        }
    }
    Ok(None)
}

fn same_snapshot(
    left: &Inventory,
    left_tar: &mut ComparisonFile,
    right: &Inventory,
    right_tar: &mut ComparisonFile,
) -> io::Result<bool> {
    if left.members.len() != right.members.len()
        || left.members.iter().zip(&right.members).any(|(a, b)| {
            (&a.name, a.directory, a.mode, a.size) != (&b.name, b.directory, b.mode, b.size)
        })
    {
        return Ok(false);
    }
    let mut left_buf = [0; 64 * 1024];
    let mut right_buf = [0; 64 * 1024];
    for (a, b) in left.members.iter().zip(&right.members) {
        left_tar.seek(SeekFrom::Start(a.offset))?;
        right_tar.seek(SeekFrom::Start(b.offset))?;
        let mut remaining = a.size;
        while remaining > 0 {
            let length = remaining.min(left_buf.len() as u64) as usize;
            left_tar.read_exact(&mut left_buf[..length])?;
            right_tar.read_exact(&mut right_buf[..length])?;
            if left_buf[..length] != right_buf[..length] {
                return Ok(false);
            }
            remaining -= length as u64;
        }
    }
    Ok(true)
}

fn check_comparison_time(deadline: Instant) -> io::Result<()> {
    if Instant::now() >= deadline {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "automatic backup comparison budget expired",
        ))
    } else {
        Ok(())
    }
}

// Only optional comparisons use the deadline. Staging and exact-digest
// verification still complete under the ordinary backup rules.
struct ComparisonFile<'a>(&'a mut File, Instant);

impl Read for ComparisonFile<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        check_comparison_time(self.1)?;
        self.0.read(bytes)
    }
}

impl Write for ComparisonFile<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        check_comparison_time(self.1)?;
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Seek for ComparisonFile<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        check_comparison_time(self.1)?;
        self.0.seek(pos)
    }
}

fn open_archive(parent: &File, leaf: &str) -> io::Result<File> {
    let before = statat(parent, leaf, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile
        || before.st_nlink != 1
        || before.st_uid != rustix::process::geteuid().as_raw()
        || before.st_mode & 0o077 != 0
    {
        return Err(invalid("archive must be an owner-private regular file"));
    }
    let fd = File::from(openat(
        parent,
        leaf,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    if stamp(before) != stamp(fstat(&fd)?) {
        return Err(invalid("archive changed while opening"));
    }
    Ok(fd)
}

pub fn restore_hermes(source: &str, sha256: &str, output: &str) -> io::Result<Value> {
    restore_archive(source, sha256, output, false)
}
pub fn restore_private_archive(source: &str, sha256: &str, output: &str) -> io::Result<Value> {
    restore_archive(source, sha256, output, true)
}
fn restore_archive(source: &str, sha256: &str, output: &str, private: bool) -> io::Result<Value> {
    let (source_parent_path, archive_name, source_parent) = named_parent(source)?;
    if private {
        private_directory(&source_parent)?;
    }
    let mut archive = open_archive(&source_parent, archive_name)?;
    let original = stamp(fstat(&archive)?);
    let (parent_path, leaf, parent) = named_parent(output)?;
    private_directory(&parent)?;
    let mut scratch = open_scratch(&parent)?;
    let mut inventory = inspect(&mut archive, &mut scratch, sha256)?;
    if original != stamp(fstat(&archive)?)
        || original
            != stamp(statat(
                &source_parent,
                archive_name,
                AtFlags::SYMLINK_NOFOLLOW,
            )?)
    {
        return Err(invalid("archive changed during validation"));
    }
    let staging_name = nonce("restore")?;
    mkdirat(&parent, staging_name.as_str(), PRIVATE_DIRECTORY)?;
    let staging = subdir(&parent, &staging_name)?;
    private_directory(&staging)?;
    inventory.members.sort_by(|a, b| a.name.cmp(&b.name));
    for member in &inventory.members {
        let mut parts = member.name.split('/').peekable();
        let mut dir = staging.try_clone()?;
        let leaf = loop {
            let part = parts.next().ok_or_else(|| invalid("empty skills member"))?;
            if parts.peek().is_none() {
                break part;
            }
            dir = subdir(&dir, part)?;
        };
        if member.directory {
            mkdirat(&dir, leaf, PRIVATE_DIRECTORY)?;
            subdir(&dir, leaf)?.sync_all()?;
        } else {
            let mut file = new_file(&dir, leaf)?;
            scratch.seek(SeekFrom::Start(member.offset))?;
            if io::copy(&mut (&mut scratch).take(member.size), &mut file)? != member.size {
                return Err(invalid("validated skills file is truncated"));
            }
            if member.mode & 0o111 != 0 {
                fchmod(&file, PRIVATE_DIRECTORY)?;
            }
            file.sync_all()?;
        }
        dir.sync_all()?;
    }
    staging.sync_all()?;
    if private {
        same_directory(source_parent_path, &source_parent)?;
        private_directory(&source_parent)?;
    }
    same_directory(parent_path, &parent)?;
    private_directory(&parent)?;
    crate::platform::rename_directory_noreplace(&parent, staging_name.as_str(), &parent, leaf)?;
    parent.sync_all()?;
    Ok(
        json!({"output": output, "skills": format!("{output}/skills"), "sha256": inventory.sha256, "files": inventory.files}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
        path::PathBuf,
    };

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(nonce("test").unwrap());
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            Self(root)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn automatic_comparison_timeout_still_publishes_and_reuses_exact_archive() {
        use flate2::{read::GzDecoder, write::GzEncoder, Compression};
        let fixture = Fixture::new();
        let profile = fixture.0.join("profile");
        let skills = profile.join("skills");
        let output = fixture.0.join("archives");
        fs::create_dir_all(&skills).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&output).unwrap();
        fs::write(skills.join("SKILL.md"), "synthetic backup").unwrap();
        let native =
            backup_hermes_if_changed(profile.to_str().unwrap(), output.to_str().unwrap()).unwrap();
        let path = native["archive"].as_str().unwrap();
        let mut decoder = GzDecoder::new(File::open(path).unwrap());
        let mut encoder = GzEncoder::new(Vec::new(), Compression::none());
        io::copy(&mut decoder, &mut encoder).unwrap();
        let alternate = encoder.finish().unwrap();
        let digest = format!("{:x}", Sha256::digest(&alternate));
        assert_ne!(digest, native["sha256"].as_str().unwrap());
        let alternate_path = output.join(format!(
            "{AUTO_ARCHIVE_PREFIX}{digest}{AUTO_ARCHIVE_SUFFIX}"
        ));
        fs::write(&alternate_path, &alternate).unwrap();
        fs::set_permissions(&alternate_path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(path).unwrap();
        let expired = || {
            write_archive(
                skills.to_str().unwrap(),
                output.to_str().unwrap(),
                |digest| format!("{AUTO_ARCHIVE_PREFIX}{digest}{AUTO_ARCHIVE_SUFFIX}"),
                Some(Instant::now()),
            )
            .unwrap()
        };
        assert_eq!(expired(), native);
        assert_eq!(expired()["created"], false);
        assert_eq!(fs::read(alternate_path).unwrap(), alternate);
        assert_eq!(fs::read_dir(output).unwrap().count(), 2);
    }

    #[test]
    fn backup_restore_is_skills_only_and_never_clobbers() {
        let fixture = Fixture::new();
        let profile = fixture.0.join("profile");
        let skills = profile.join("skills");
        let item = skills.join("fixture");
        fs::create_dir_all(&item).unwrap();
        fs::write(profile.join(".env"), "synthetic-secret-not-backed-up").unwrap();
        fs::create_dir(skills.join(".skillstore")).unwrap();
        fs::write(
            skills.join(".skillstore/private"),
            "synthetic-state-not-backed-up",
        )
        .unwrap();
        let task = item.join("run.sh");
        fs::write(&task, "printf hello").unwrap();
        fs::set_permissions(&task, fs::Permissions::from_mode(0o755)).unwrap();
        let archive = fixture.0.join("one.tar.gz");
        let archive_name = archive.to_str().unwrap();
        let profile_name = profile.to_str().unwrap();
        let backed = backup_hermes(profile_name, archive_name).unwrap();
        let digest = backed["sha256"].as_str().unwrap();
        assert_eq!(backed["files"], 1);
        assert_eq!(
            backup_hermes(profile_name, archive_name)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            fs::metadata(&archive).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let output = fixture.0.join("recovery");
        let output_name = output.to_str().unwrap();
        assert!(restore_hermes(archive_name, &"0".repeat(64), output_name).is_err());
        assert!(!output.exists());
        restore_hermes(archive_name, digest, output_name).unwrap();
        assert_eq!(
            fs::read_to_string(output.join("skills/fixture/run.sh")).unwrap(),
            "printf hello"
        );
        assert_eq!(
            fs::metadata(output.join("skills/fixture/run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert!(!output.join(".env").exists());
        assert!(!output.join("skills/.skillstore").exists());
        assert_eq!(
            restore_hermes(archive_name, digest, output_name)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
    }
}
