//! Descriptor-based Linux wrappers around the portable Hermes archive codec.
use crate::hermes_backup::{inspect, Encoder};
use rustix::fs::{
    fchmod, fstat, mkdirat, open, openat, renameat_with, statat, unlinkat, AtFlags, Dir, FileType,
    Mode, OFlags, RenameFlags,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

const PRIVATE_FILE: Mode = Mode::RUSR.union(Mode::WUSR);
const PRIVATE_DIRECTORY: Mode = PRIVATE_FILE.union(Mode::XUSR);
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
) -> io::Result<()> {
    if depth > 32 {
        return Err(invalid("skills tree exceeds its depth limit"));
    }
    let original = stamp(fstat(source)?);
    let mut names = Vec::new();
    for entry in Dir::read_from(source)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .to_str()
            .map_err(|_| invalid("skill filename is not UTF-8"))?;
        if matches!(name, "." | "..") || depth == 0 && name == ".skillstore" {
            continue;
        }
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
                encoder.add_directory(&entry_path)?;
                add_tree(&child, &entry_path, depth + 1, encoder, files)?;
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
                let executable = fstat(&file)?.st_mode & 0o111 != 0;
                encoder.add_file_with_mode(&entry_path, size, executable, &file)?;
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

pub fn archive_skills(
    skills_root: &str,
    destination: &str,
    filename_for_digest: impl FnOnce(&str) -> String,
) -> io::Result<Value> {
    let skills = directory(skills_root)?;
    let parent = directory(destination)?;
    if Path::new(destination).starts_with(skills_root) {
        return Err(invalid("output must not be within the skills directory"));
    }
    private_directory(&parent)?;
    let partial = nonce("backup")?;
    let mut archive = new_file(&parent, &partial)?;
    let result = (|| {
        let mut encoder = Encoder::new(&mut archive);
        encoder.add_directory("skills")?;
        let mut files = 0;
        add_tree(&skills, "skills", 0, &mut encoder, &mut files)?;
        encoder.finish()?;
        archive.sync_all()?;
        let digest = sha256(&mut archive)?;
        let leaf = filename_for_digest(&digest);
        if matches!(leaf.as_str(), "" | "." | "..") || leaf.contains('/') {
            return Err(invalid("invalid archive output filename"));
        }
        same_directory(skills_root, &skills)?;
        same_directory(destination, &parent)?;
        private_directory(&parent)?;
        renameat_with(
            &parent,
            partial.as_str(),
            &parent,
            leaf.as_str(),
            RenameFlags::NOREPLACE,
        )?;
        parent.sync_all()?;
        Ok(json!({"archive": format!("{destination}/{leaf}"), "sha256": digest, "files": files}))
    })();
    if result.is_err() {
        let _ = unlinkat(&parent, partial.as_str(), AtFlags::empty());
    }
    result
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
    let scratch_name = nonce("expanded")?;
    let mut scratch = new_file(&parent, &scratch_name)?;
    unlinkat(&parent, scratch_name.as_str(), AtFlags::empty())?;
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
            if member.executable {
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
    renameat_with(
        &parent,
        staging_name.as_str(),
        &parent,
        leaf,
        RenameFlags::NOREPLACE,
    )?;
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
