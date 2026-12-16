//! Read-only exact release inspection for a Python-created local registry.
//!
//! This is not a registry implementation or a recovery engine. It opens an
//! existing registry under a shared lock, refuses pending transactions, and
//! never creates paths. Registry descendants are opened relative to directory
//! descriptors without following symlinks. The caller chooses the root path
//! (including its ancestors). Only canonical ASCII version paths are supported.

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
    NotFound(&'static str),
    InvalidRecord(&'static str),
    Io(&'static str, std::io::Error),
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => f.write_str("invalid skill name"),
            Self::InvalidVersion => {
                f.write_str("expected an ASCII MAJOR.MINOR.PATCH[-prerelease] version")
            }
            Self::Busy => f.write_str("registry is busy; try again"),
            Self::PendingTransaction => {
                f.write_str("registry transaction pending; use the Python registry to recover it")
            }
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
    crate::version::Version::parse(version).is_ok()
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
        if !valid_name(name) {
            return Err(RegistryError::InvalidName);
        }
        if !valid_version(version) {
            return Err(RegistryError::InvalidVersion);
        }
        self.with_read_lock(|root| {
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
            Ok(record)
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
    fn accepts_canonical_versions_without_machine_integer_limit() {
        assert!(valid_version("184467440737095516161.0.1"));
        assert!(valid_version("0.1.2-alpha.-.x"));
        assert!(!valid_version("01.2.3"));
        assert!(!valid_version("1.2.3-rc.01"));
        assert!(!valid_version("1.2.3\n"));
    }
}
