//! Read-only release inspection for a Python-created local registry.
//!
//! This is not yet a complete registry implementation or a recovery engine. It opens an
//! existing registry under a shared lock, refuses pending transactions, and
//! never creates paths. Registry descendants are opened relative to directory
//! descriptors without following symlinks. The caller chooses the root path
//! (including its ancestors). Recorded version paths retain their original spellings.

use rustix::{
    fd::{AsFd, OwnedFd},
    fs::{self, AtFlags, FlockOperation, Mode, OFlags},
    io::Errno,
};
use serde_json::Value;
use std::{error::Error, fmt, fs::File, io::Read, path::Path};

const MAX_JSON_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Debug)]
pub enum RegistryError {
    InvalidName,
    InvalidVersion,
    Busy,
    PendingTransaction,
    NoReviewedRelease,
    Package(crate::package::PackageError),
    Tree(crate::package_tree::TreeError),
    Catalog(crate::catalog::CatalogError),
    NotFound(&'static str),
    InvalidRecord(&'static str),
    Io(&'static str, std::io::Error),
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => f.write_str("invalid skill name"),
            Self::InvalidVersion => {
                f.write_str("expected a recorded MAJOR.MINOR.PATCH[-prerelease] version")
            }
            Self::Busy => f.write_str("registry is busy; try again"),
            Self::PendingTransaction => {
                f.write_str("registry transaction pending; use the Python registry to recover it")
            }
            Self::Package(error) => fmt::Display::fmt(error, f),
            Self::Tree(error) => fmt::Display::fmt(error, f),
            Self::Catalog(error) => fmt::Display::fmt(error, f),
            Self::NoReviewedRelease => f.write_str("skill has no reviewed release"),
            Self::NotFound(path) => write!(f, "registry entry not found: {path}"),
            Self::InvalidRecord(path) => write!(f, "invalid registry record: {path}"),
            Self::Io(path, error) => write!(f, "cannot read registry entry {path}: {error}"),
        }
    }
}

impl Error for RegistryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(_, error) => Some(error),
            Self::Package(error) => Some(error),
            Self::Tree(error) => Some(error),
            Self::Catalog(error) => Some(error),
            _ => None,
        }
    }
}

fn access_error(label: &'static str, error: Errno) -> RegistryError {
    match error {
        Errno::NOENT => RegistryError::NotFound(label),
        error => RegistryError::Io(label, error.into()),
    }
}

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW
}

fn directory_at(
    parent: &impl AsFd,
    name: &str,
    label: &'static str,
) -> Result<OwnedFd, RegistryError> {
    fs::openat(parent, name, directory_flags(), Mode::empty()).map_err(|e| access_error(label, e))
}

fn regular_at(parent: &impl AsFd, name: &'static str) -> Result<File, RegistryError> {
    let fd = fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|e| access_error(name, e))?;
    let file = File::from(fd);
    if !file
        .metadata()
        .map_err(|e| RegistryError::Io(name, e))?
        .is_file()
    {
        return Err(RegistryError::InvalidRecord(name));
    }
    Ok(file)
}

fn object_at(parent: &impl AsFd, name: &'static str) -> Result<Value, RegistryError> {
    let mut bytes = Vec::new();
    regular_at(parent, name)?
        .take(MAX_JSON_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| RegistryError::Io(name, e))?;
    if bytes.len() as u64 > MAX_JSON_BYTES {
        return Err(RegistryError::InvalidRecord(name));
    }
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|_| RegistryError::InvalidRecord(name))?;
    if !value.is_object() {
        return Err(RegistryError::InvalidRecord(name));
    }
    Ok(value)
}

fn valid_name(name: &str) -> bool {
    name.split('-').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

fn valid_version(version: &str) -> bool {
    crate::recorded_version::RecordedVersion::parse(version).is_ok()
}

fn validate_release_path(name: &str, version: &str) -> Result<(), RegistryError> {
    if !valid_name(name) {
        return Err(RegistryError::InvalidName);
    }
    if !valid_version(version) {
        return Err(RegistryError::InvalidVersion);
    }
    Ok(())
}

fn open_release(
    root: &OwnedFd,
    name: &str,
    version: &str,
) -> Result<(OwnedFd, Value), RegistryError> {
    let skills = directory_at(root, "skills", "skills")?;
    let skill = directory_at(&skills, name, "skill")?;
    let versions = directory_at(&skill, "versions", "versions")?;
    let release = directory_at(&versions, version, "version")?;
    let record = object_at(&release, "release.json")?;
    if record.get("name").and_then(Value::as_str) != Some(name)
        || record.get("version").and_then(Value::as_str) != Some(version)
    {
        return Err(RegistryError::InvalidRecord("release.json"));
    }
    Ok((release, record))
}

fn optional_directory_at(
    parent: &impl AsFd,
    name: &std::ffi::CStr,
) -> Result<Option<OwnedFd>, RegistryError> {
    match fs::openat(parent, name, directory_flags(), Mode::empty()) {
        Ok(dir) => Ok(Some(dir)),
        Err(Errno::NOTDIR) => {
            let stat = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|e| access_error("registry directory", e))?;
            if fs::FileType::from_raw_mode(stat.st_mode) == fs::FileType::Symlink {
                return Err(RegistryError::InvalidRecord("registry directory"));
            }
            Ok(None)
        }
        Err(e) => Err(access_error("registry directory", e)),
    }
}

fn release_records(skill: &OwnedFd, name: &str) -> Result<Vec<Value>, RegistryError> {
    let versions = directory_at(skill, "versions", "versions")?;
    let entries = fs::Dir::read_from(&versions).map_err(|e| access_error("versions", e))?;
    let mut records = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| access_error("version", e))?;
        let component = entry.file_name();
        if component.to_bytes().starts_with(b".") {
            continue;
        }
        let Some(candidate) = optional_directory_at(&versions, component)? else {
            continue;
        };
        let record = match object_at(&candidate, "release.json") {
            Ok(record) => record,
            Err(RegistryError::NotFound(_)) => continue,
            Err(e) => return Err(e),
        };
        let version = component
            .to_str()
            .map_err(|_| RegistryError::InvalidRecord("version"))?;
        if record.get("name").and_then(Value::as_str) != Some(name)
            || record.get("version").and_then(Value::as_str) != Some(version)
        {
            return Err(RegistryError::InvalidRecord("release.json"));
        }
        records.push(record);
    }
    Ok(records)
}

fn verified_tree(
    root: &OwnedFd,
    name: &str,
    version: &str,
) -> Result<crate::package::Tree, RegistryError> {
    let (release, record) = open_release(root, name, version)?;
    let expected = record
        .get("digest")
        .and_then(Value::as_str)
        .ok_or(RegistryError::InvalidRecord("release.json"))?;
    let dir = directory_at(&release, "package", "package")?;
    let files = crate::package_tree::read_tree_at(dir).map_err(RegistryError::Tree)?;
    crate::package::verify_digest(&files, expected, &format!("{name}@{version}"))
        .map_err(RegistryError::Package)?;
    Ok(files)
}

#[derive(Debug)]
pub struct Registry {
    root: OwnedFd,
}

impl Registry {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, RegistryError> {
        let root = fs::open(path.as_ref(), directory_flags(), Mode::empty())
            .map_err(|e| access_error("registry root", e))?;
        let registry = Self { root };
        registry.with_read_lock(|root| {
            let config = object_at(root, "store.json")?;
            if config.get("format").and_then(Value::as_u64) != Some(1)
                || !config
                    .get("store_id")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
            {
                return Err(RegistryError::InvalidRecord("store.json"));
            }
            Ok(())
        })?;
        Ok(registry)
    }

    /// Return the existing release JSON unchanged on an ordinary registry:
    /// `skills/<name>/versions/<version>/release.json`. No scan, index, or
    /// fallback to a version stored in a disagreeing directory.
    pub fn release(&self, name: &str, version: &str) -> Result<Value, RegistryError> {
        validate_release_path(name, version)?;
        self.with_read_lock(|root| Ok(open_release(root, name, version)?.1))
    }

    /// Read an exact package and verify its recorded digest under one shared
    /// lock. This creates no paths and never recovers a pending transaction.
    pub fn package(&self, name: &str, version: &str) -> Result<Vec<u8>, RegistryError> {
        validate_release_path(name, version)?;
        self.with_read_lock(|root| {
            let files = verified_tree(root, name, version)?;
            crate::package::pack(&files).map_err(RegistryError::Package)
        })
    }

    /// Compare exact releases after verifying both trees under one shared lock.
    pub fn diff(
        &self,
        name: &str,
        from: &str,
        to: &str,
    ) -> Result<crate::diff::DiffReport, RegistryError> {
        validate_release_path(name, from)?;
        validate_release_path(name, to)?;
        self.with_read_lock(|root| {
            let before = verified_tree(root, name, from)?;
            let after = verified_tree(root, name, to)?;
            Ok(crate::diff::diff_trees(
                &before,
                &after,
                &format!("{name}@{from}"),
                &format!("{name}@{to}"),
            ))
        })
    }

    /// Match Python's latest reviewed stable or prerelease selection, including
    /// existing recorded version spellings. New release syntax stays strict.
    pub fn latest_reviewed(&self, name: &str) -> Result<Value, RegistryError> {
        if !valid_name(name) {
            return Err(RegistryError::InvalidName);
        }
        self.with_read_lock(|root| {
            let skills = directory_at(root, "skills", "skills")?;
            let skill = directory_at(&skills, name, "skill")?;
            let releases = release_records(&skill, name)?;
            let ordered =
                crate::catalog::order_releases(&releases).map_err(RegistryError::Catalog)?;
            ordered
                .latest_reviewed()
                .cloned()
                .ok_or(RegistryError::NoReviewedRelease)
        })
    }

    /// Project the local catalog without creating a cache or changing state.
    pub fn list_skills(
        &self,
        query: Option<&str>,
        include_unreviewed: bool,
    ) -> Result<Vec<Value>, RegistryError> {
        self.with_read_lock(|root| {
            let skills = match directory_at(root, "skills", "skills") {
                Ok(dir) => dir,
                Err(RegistryError::NotFound(_)) => return Ok(Vec::new()),
                Err(err) => return Err(err),
            };
            let mut store = Vec::new();
            for entry in fs::Dir::read_from(&skills).map_err(|e| access_error("skills", e))? {
                let entry = entry.map_err(|e| access_error("skill", e))?;
                let component = entry.file_name();
                if component.to_bytes().starts_with(b".") {
                    continue;
                }
                let Some(skill) = optional_directory_at(&skills, component)? else {
                    continue;
                };
                let name = component.to_str().map_err(|_| RegistryError::InvalidName)?;
                if !valid_name(name) {
                    return Err(RegistryError::InvalidName);
                }
                store.push((name.to_owned(), release_records(&skill, name)?));
            }
            crate::catalog::list_skills(
                store
                    .iter()
                    .map(|(name, records)| (name.as_str(), records.as_slice())),
                query,
                include_unreviewed,
            )
            .map_err(RegistryError::Catalog)
        })
    }

    fn with_read_lock<T>(
        &self,
        action: impl FnOnce(&OwnedFd) -> Result<T, RegistryError>,
    ) -> Result<T, RegistryError> {
        let lock = regular_at(&self.root, ".lock")?;
        fs::flock(&lock, FlockOperation::NonBlockingLockShared).map_err(|error| {
            if error == Errno::AGAIN {
                RegistryError::Busy
            } else {
                access_error(".lock", error)
            }
        })?;
        match fs::statat(&self.root, ".transaction.json", AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Err(RegistryError::PendingTransaction),
            Err(Errno::NOENT) => action(&self.root),
            Err(error) => Err(access_error(".transaction.json", error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn exact_release_returns_unmodified_record_and_never_replays_journal() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("store.json"),
            r#"{"format":1,"store_id":"store-test"}"#,
        )
        .unwrap();
        fs::write(home.path().join(".lock"), b"").unwrap();
        let release = home.path().join("skills/demo/versions/1.2.3-rc.1");
        fs::create_dir_all(&release).unwrap();
        let record = serde_json::json!({"name":"demo","version":"1.2.3-rc.1","status":"pending",
            "provenance":{"origin":"fixture"}, "preserve_unknown":[1,"two"]});
        fs::write(release.join("release.json"), record.to_string()).unwrap();
        let registry = Registry::open(home.path()).unwrap();
        assert_eq!(registry.release("demo", "1.2.3-rc.1").unwrap(), record);
        assert!(matches!(
            registry.release("demo", "1.2.3"),
            Err(RegistryError::NotFound(_))
        ));
        {
            let writer = fs::File::open(home.path().join(".lock")).unwrap();
            rustix::fs::flock(&writer, FlockOperation::NonBlockingLockExclusive).unwrap();
            assert!(matches!(
                registry.release("demo", "1.2.3-rc.1"),
                Err(RegistryError::Busy)
            ));
        }
        let journal = home.path().join(".transaction.json");
        fs::write(&journal, "{}").unwrap();
        assert!(matches!(
            registry.release("demo", "1.2.3-rc.1"),
            Err(RegistryError::PendingTransaction)
        ));
        assert_eq!(fs::read_to_string(journal).unwrap(), "{}");
    }

    #[test]
    fn accepts_recorded_versions_without_broadening_new_version_admission() {
        assert!(valid_version("184467440737095516161.0.1"));
        assert!(valid_version("0.1.2-alpha.-.x"));
        assert!(!valid_version("01.2.3"));
        assert!(!valid_version("1.2.3-rc.01"));
        assert!(valid_version("1.2.3\n"));
        assert!(crate::version::Version::parse("1.2.3\n").is_err());
    }
}
