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
use serde_json::{json, Value};
use std::{error::Error, fmt, fs::File, io::Read, path::Path};

const MAX_JSON_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Debug)]
pub enum RegistryError {
    InvalidName,
    InvalidVersion,
    Busy,
    PendingTransaction,
    NoReviewedRelease,
    InstructionsNotReviewed,
    InstructionsDigestMismatch,
    InstructionsIntegrity,
    Package(crate::package::PackageError),
    Tree(crate::package_tree::TreeError),
    Catalog(crate::catalog::CatalogError),
    NotFound(&'static str),
    LookupNotFound(String),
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
            Self::InstructionsNotReviewed => {
                f.write_str("instructions are available for reviewed catalog releases")
            }
            Self::InstructionsDigestMismatch => f.write_str("the selected release digest differs"),
            Self::InstructionsIntegrity => {
                f.write_str("the selected release package failed verification")
            }
            Self::NotFound(path) => write!(f, "registry entry not found: {path}"),
            Self::LookupNotFound(message) => f.write_str(message),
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

fn no_skill(name: &str) -> RegistryError {
    RegistryError::LookupNotFound(format!(
        "no skill named {} in the store",
        crate::validation::repr(name)
    ))
}

fn missing_as(error: RegistryError, message: impl FnOnce() -> RegistryError) -> RegistryError {
    match error {
        RegistryError::NotFound(_) => message(),
        other => other,
    }
}

fn validate_release_path(name: &str, version: &str) -> Result<(), RegistryError> {
    if !valid_name(name) {
        return Err(no_skill(name));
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
    let skill =
        directory_at(&skills, name, "skill").map_err(|e| missing_as(e, || no_skill(name)))?;
    let versions = directory_at(&skill, "versions", "versions")
        .map_err(|e| missing_as(e, || no_skill(name)))?;
    let no_version = || {
        RegistryError::LookupNotFound(format!(
            "skill {} has no version {version}",
            crate::validation::repr(name)
        ))
    };
    let release =
        directory_at(&versions, version, "version").map_err(|e| missing_as(e, no_version))?;
    let record = object_at(&release, "release.json").map_err(|e| missing_as(e, no_version))?;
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

fn audit_entries(root: &OwnedFd) -> Result<Vec<Value>, RegistryError> {
    const MAX_AUDIT_BYTES: u64 = 64 * 1024 * 1024;
    let file = match regular_at(root, "audit.jsonl") {
        Ok(file) => file,
        Err(RegistryError::NotFound(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut raw = Vec::new();
    file.take(MAX_AUDIT_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| RegistryError::Io("audit.jsonl", e))?;
    if raw.len() as u64 > MAX_AUDIT_BYTES {
        return Err(RegistryError::InvalidRecord("audit.jsonl"));
    }
    let mut entries = Vec::new();
    for line in raw
        .split(|b| *b == b'\n')
        .filter(|line| !line.iter().all(|b| b.is_ascii_whitespace()))
    {
        entries.push(
            serde_json::from_slice(line)
                .map_err(|_| RegistryError::InvalidRecord("audit.jsonl"))?,
        );
    }
    Ok(entries)
}

fn proposal_records(root: &OwnedFd) -> Result<Vec<Value>, RegistryError> {
    let proposals = match directory_at(root, "proposals", "proposals") {
        Ok(dir) => dir,
        Err(RegistryError::NotFound(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut result = Vec::new();
    for row in fs::Dir::read_from(&proposals).map_err(|e| access_error("proposals", e))? {
        let row = row.map_err(|e| access_error("proposal", e))?;
        if row.file_name().to_bytes().starts_with(b".") {
            continue;
        }
        let Some(dir) = optional_directory_at(&proposals, row.file_name())? else {
            continue;
        };
        let record = match object_at(&dir, "proposal.json") {
            Ok(record) => record,
            Err(RegistryError::NotFound(_)) => continue,
            Err(e) => return Err(e),
        };
        let name = row
            .file_name()
            .to_str()
            .map_err(|_| RegistryError::InvalidRecord("proposal directory"))?;
        if record["id"].as_str() != Some(name) {
            return Err(RegistryError::InvalidRecord("proposal.json"));
        }
        result.push(record);
    }
    result.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(result)
}

fn proposal_id_valid(id: &str) -> bool {
    id.len() <= 255
        && id.chars().any(char::is_alphanumeric)
        && id.chars().all(|c| c == '-' || c.is_alphanumeric())
}

fn proposal_tree(root: &OwnedFd, id: &str) -> Result<(Value, crate::package::Tree), RegistryError> {
    if !proposal_id_valid(id) {
        return Err(RegistryError::InvalidName);
    }
    let no_proposal =
        || RegistryError::LookupNotFound(format!("no proposal {}", crate::validation::repr(id)));
    let proposals =
        directory_at(root, "proposals", "proposals").map_err(|e| missing_as(e, no_proposal))?;
    let dir = directory_at(&proposals, id, "proposal").map_err(|e| missing_as(e, no_proposal))?;
    let record = object_at(&dir, "proposal.json").map_err(|e| missing_as(e, no_proposal))?;
    if record["id"].as_str() != Some(id) {
        return Err(RegistryError::InvalidRecord("proposal.json"));
    }
    let expected = record["digest"]
        .as_str()
        .ok_or(RegistryError::InvalidRecord("proposal.json"))?;
    let pack = directory_at(&dir, "package", "package")?;
    let files = crate::package_tree::read_tree_at(pack).map_err(RegistryError::Tree)?;
    crate::package::verify_digest(&files, expected, &format!("proposal {id}"))
        .map_err(RegistryError::Package)?;
    Ok((record, files))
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
    read_verified_release_tree(&release, expected, &format!("{name}@{version}"))
}

fn read_verified_release_tree(
    release: &OwnedFd,
    expected: &str,
    label: &str,
) -> Result<crate::package::Tree, RegistryError> {
    let dir = directory_at(release, "package", "package")?;
    let files = crate::package_tree::read_tree_at(dir).map_err(RegistryError::Tree)?;
    crate::package::verify_digest(&files, expected, label).map_err(RegistryError::Package)?;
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

    /// CLI-style catalog metadata for a single skill.
    pub fn skill_info(&self, name: &str) -> Result<Value, RegistryError> {
        if !valid_name(name) {
            return Err(no_skill(name));
        }
        self.with_read_lock(|root| {
            let skills = directory_at(root, "skills", "skills")?;
            let dir = directory_at(&skills, name, "skill").map_err(|e| missing_as(e, || no_skill(name)))?;
            let records = release_records(&dir, name).map_err(|e| missing_as(e, || no_skill(name)))?;
            let ordered = crate::catalog::order_releases(&records).map_err(RegistryError::Catalog)?;
            let latest = ordered.latest_reviewed();
            let shown = latest.or_else(|| ordered.iter().last()).ok_or(RegistryError::NotFound("release"))?;
            let versions = ordered.iter().map(|record| json!({
                "version": record["version"], "status": record["status"], "digest": record["digest"],
                "submitted_by": record["provenance"]["submitted_by"]["actor"],
                "submitted_at": record["provenance"]["submitted_at"],
                "reviewed_by": record["review"]["reviewer"],
                "changelog": record.get("changelog").cloned().unwrap_or_else(|| json!("")),
            })).collect::<Vec<_>>();
            let mut open_proposals = Vec::new();
            let proposals = match directory_at(root, "proposals", "proposals") {
                Ok(dir) => Some(dir),
                Err(RegistryError::NotFound(_)) => None,
                Err(e) => return Err(e),
            };
            if let Some(proposals) = proposals {
                for entry in fs::Dir::read_from(&proposals).map_err(|e| access_error("proposals", e))? {
                    let entry = entry.map_err(|e| access_error("proposal", e))?;
                    let part = entry.file_name();
                    if part.to_bytes().starts_with(b".") { continue; }
                    let Some(dir) = optional_directory_at(&proposals, part)? else { continue };
                    let proposal = match object_at(&dir, "proposal.json") {
                        Ok(p) => p,
                        Err(RegistryError::NotFound(_)) => continue,
                        Err(e) => return Err(e),
                    };
                    if proposal["skill"] == name && proposal["status"] == "open" {
                        let id = proposal["id"].as_str().ok_or(RegistryError::InvalidRecord("proposal.json"))?;
                        open_proposals.push(id.to_owned());
                    }
                }
            }
            open_proposals.sort();
            Ok(json!({
                "name": name, "description": shown.get("description").cloned().unwrap_or_else(|| json!("")),
                "latest_reviewed": latest.map(|record| &record["version"]),
                "versions": versions, "open_proposals": open_proposals,
            }))
        })
    }

    pub fn audit(&self, limit: usize) -> Result<Vec<Value>, RegistryError> {
        self.with_read_lock(|root| {
            let mut entries = audit_entries(root)?;
            if limit != 0 {
                return Ok(entries.split_off(entries.len().saturating_sub(limit)));
            }
            Ok(entries)
        })
    }

    pub fn info(&self, location: &str, version: &str) -> Result<Value, RegistryError> {
        self.with_read_lock(|root| {
            let config = object_at(root, "store.json")?;
            let count = match directory_at(root, "skills", "skills") {
                Ok(skills) => {
                    let mut count = 0;
                    for row in fs::Dir::read_from(&skills).map_err(|e| access_error("skills", e))? {
                        let row = row.map_err(|e| access_error("skill", e))?;
                        if !row.file_name().to_bytes().starts_with(b".")
                            && optional_directory_at(&skills, row.file_name())?.is_some()
                        {
                            count += 1;
                        }
                    }
                    count
                }
                Err(RegistryError::NotFound(_)) => 0,
                Err(err) => return Err(err),
            };
            Ok(json!({
                "store_id": config["store_id"], "format": config["format"], "location": location,
                "created_at": config["created_at"], "policy": config["policy"], "skills": count,
                "server_version": version,
            }))
        })
    }

    pub fn proposal(&self, id: &str) -> Result<Value, RegistryError> {
        self.with_read_lock(|root| {
            if !proposal_id_valid(id) {
                return Err(RegistryError::InvalidName);
            }
            let proposals = directory_at(root, "proposals", "proposals")?;
            let dir = directory_at(&proposals, id, "proposal")?;
            let record = object_at(&dir, "proposal.json")?;
            if record["id"].as_str() != Some(id) {
                return Err(RegistryError::InvalidRecord("proposal.json"));
            }
            Ok(record)
        })
    }

    pub fn proposals(&self, skill: Option<&str>) -> Result<Vec<Value>, RegistryError> {
        self.with_read_lock(|root| {
            Ok(proposal_records(root)?.into_iter()
                .filter(|record| skill.is_none_or(|name| name.is_empty() || record["skill"] == name))
                .map(|record| json!({
                    "id": record["id"], "skill": record["skill"], "base_version": record["base_version"],
                    "status": record["status"], "rationale": record["rationale"], "digest": record["digest"],
                    "submitted_by": record["submitted_by"], "submitted_at": record["submitted_at"],
                    "decision": record["decision"],
                })).collect())
        })
    }

    pub fn proposal_diff(&self, id: &str) -> Result<Value, RegistryError> {
        self.with_read_lock(|root| {
            let (record, proposed) = proposal_tree(root, id)?;
            let name = record["skill"]
                .as_str()
                .ok_or(RegistryError::InvalidRecord("proposal.json"))?;
            let old = record["base_version"]
                .as_str()
                .ok_or(RegistryError::InvalidRecord("proposal.json"))?;
            validate_release_path(name, old)?;
            let base = verified_tree(root, name, old)?;
            let result = crate::diff::diff_trees(
                &base,
                &proposed,
                &format!("{name}@{old}"),
                &format!("proposal-{id}"),
            );
            let mut value = serde_json::to_value(result)
                .map_err(|_| RegistryError::InvalidRecord("proposal diff"))?;
            value["id"] = json!(id);
            value["skill"] = json!(name);
            value["base_version"] = json!(old);
            Ok(value)
        })
    }

    pub fn verify(&self) -> Result<Value, RegistryError> {
        use std::collections::BTreeMap;
        self.with_read_lock(|root| {
            let mut problems = Vec::new();
            let mut checked = 0;
            let entries = audit_entries(root)?;
            let mut prev = "0".repeat(64);
            for (i, e) in entries.iter().enumerate() {
                let computed = crate::audit::entry_hash(e).ok();
                if e["seq"].as_u64() != Some(i as u64) || e["prev"].as_str() != Some(&prev)
                    || computed.as_deref() != e["hash"].as_str() || computed.is_none()
                {
                    problems.push(format!("audit log entry {i} breaks the hash chain (edited, removed or reordered)"));
                    break;
                }
                prev = computed.expect("matched audit entry");
            }
            let mut reviewed = BTreeMap::new();
            let mut submitted = BTreeMap::new();
            for e in &entries {
                if let Some(subject) = e["subject"].as_str() {
                    let digest = e["details"]["digest"].as_str();
                    match e["action"].as_str() {
                        Some("version.approved") => { reviewed.insert(subject, digest); }
                        Some("version.submitted") => { submitted.insert(subject, digest); }
                        _ => {}
                    }
                }
            }
            let skills = directory_at(root, "skills", "skills")?;
            let mut seen = BTreeMap::new();
            for row in fs::Dir::read_from(&skills).map_err(|e| access_error("skills", e))? {
                let row = row.map_err(|e| access_error("skill", e))?;
                if row.file_name().to_bytes().starts_with(b".") { continue; }
                if let Some(dir) = optional_directory_at(&skills, row.file_name())? {
                    let name = row.file_name().to_str().map_err(|_| RegistryError::InvalidName)?;
                    if !valid_name(name) { return Err(RegistryError::InvalidName); }
                    seen.insert(name.to_owned(), dir);
                }
            }
            for (name, dir) in seen {
                let records = release_records(&dir, &name)?;
                let records = crate::catalog::order_releases(&records).map_err(RegistryError::Catalog)?;
                for r in records.iter() {
                    let version = r["version"].as_str().ok_or(RegistryError::InvalidRecord("release.json"))?;
                    let status = r["status"].as_str().ok_or(RegistryError::InvalidRecord("release.json"))?;
                    let digest = r["digest"].as_str().ok_or(RegistryError::InvalidRecord("release.json"))?;
                    let reference = format!("{name}@{version}");
                    checked += 1;
                    if let Err(error) = verified_tree(root, &name, version) {
                        problems.push(error.to_string());
                    }
                    let expected = if matches!(status, "reviewed" | "withdrawn") { &reviewed } else { &submitted };
                    match expected.get(reference.as_str()).copied().flatten() {
                        None => problems.push(format!("{reference} is {status} but the audit log has no matching record")),
                        Some(other) if other != digest => problems.push(format!("{reference} digest {digest} differs from the audited digest {other}")),
                        _ => {}
                    }
                }
            }
            for proposal in proposal_records(root)? {
                let id = proposal["id"].as_str().ok_or(RegistryError::InvalidRecord("proposal.json"))?;
                checked += 1;
                if let Err(error) = proposal_tree(root, id) { problems.push(error.to_string()); }
            }
            Ok(json!({"ok": problems.is_empty(), "checked": checked, "audit_entries": entries.len(), "problems": problems}))
        })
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

    /// The original exact UTF-8 contents, read under the reviewed release lock.
    pub fn instructions(
        &self,
        name: &str,
        version: &str,
        digest: &str,
    ) -> Result<String, RegistryError> {
        validate_release_path(name, version)?;
        self.with_read_lock(|root| {
            let (release, record) = open_release(root, name, version)?;
            if record["status"].as_str() != Some("reviewed") {
                return Err(RegistryError::InstructionsNotReviewed);
            }
            if record["digest"].as_str() != Some(digest) {
                return Err(RegistryError::InstructionsDigestMismatch);
            }
            let mut files =
                read_verified_release_tree(&release, digest, "selected reviewed release")
                    .map_err(|_| RegistryError::InstructionsIntegrity)?;
            if !crate::validation::validate(
                files.iter().map(|(path, file)| (path.as_str(), file)),
                Some(name),
            )
            .ok
            {
                return Err(RegistryError::InstructionsIntegrity);
            }
            let document = files
                .remove("SKILL.md")
                .ok_or(RegistryError::InstructionsIntegrity)?;
            String::from_utf8(document.content).map_err(|_| RegistryError::InstructionsIntegrity)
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
            return Err(no_skill(name));
        }
        self.with_read_lock(|root| {
            let skills = directory_at(root, "skills", "skills")?;
            let skill = directory_at(&skills, name, "skill")
                .map_err(|e| missing_as(e, || no_skill(name)))?;
            let releases =
                release_records(&skill, name).map_err(|e| missing_as(e, || no_skill(name)))?;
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
        let _lock =
            crate::platform::FlockGuard::acquire(lock, FlockOperation::NonBlockingLockShared)
                .map_err(|error| {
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
            Err(RegistryError::LookupNotFound(message))
                if message == "skill 'demo' has no version 1.2.3"
        ));
        {
            let writer = fs::File::open(home.path().join(".lock")).unwrap();
            // Parallel tests can fork while the writer is open. Unlock before
            // closing so their inherited descriptor cannot hold the fixture lock.
            let _writer = crate::platform::FlockGuard::acquire(
                writer,
                FlockOperation::NonBlockingLockExclusive,
            )
            .unwrap();
            assert!(matches!(
                registry.release("demo", "1.2.3-rc.1"),
                Err(RegistryError::Busy)
            ));
        }
        let journal = home.path().join(".transaction.json");
        fs::write(&journal, "{}").unwrap();
        let error = registry.release("demo", "1.2.3-rc.1").unwrap_err();
        assert!(
            matches!(error, RegistryError::PendingTransaction),
            "{error:?}"
        );
        assert_eq!(fs::read_to_string(&journal).unwrap(), "{}");
        fs::remove_file(journal).unwrap();
        assert_eq!(registry.release("demo", "1.2.3-rc.1").unwrap(), record);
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
