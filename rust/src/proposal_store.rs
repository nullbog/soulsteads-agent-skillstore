//! Linux proposal creation and decision publication, using the established
//! metadata journal envelope. Recover only the bounded proposal subset.

use crate::{
    audit_log::{self, strict_json},
    package::{manifest, tree_digest, Tree},
    package_stage::stage_package,
    package_tree::read_exact_tree_at,
    proposal_policy::{self, AcceptInput, CreateRequest, DecisionRequest, ProposalError},
    recorded_version::RecordedVersion,
    submission::{
        directory_flags, journal_bytes, open_dir, phase, private_regular, random_event_id,
        read_bounded, reject_existing, timestamp, versions_at, write_new, PrepareError,
    },
    version::Version,
};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FlockOperation, Mode, RenameFlags},
    io::Errno,
};
use serde_json::{json, Value};
use std::path::Path;

const JOURNAL: &str = ".transaction.json";
const LIMIT: usize = 12 * 1024 * 1024;

fn error(text: &'static str) -> PrepareError {
    PrepareError::Refused(text)
}
fn proposal_error(error: ProposalError) -> PrepareError {
    PrepareError::Proposal(Box::new(error))
}
fn dir_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && s.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}
fn proposal_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && s.bytes().any(|b| b.is_ascii_alphanumeric())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
fn json_at(parent: &OwnedFd, leaf: &str) -> Result<Value, PrepareError> {
    strict_json(&read_bounded(private_regular(parent, leaf)?, LIMIT)?).map_err(PrepareError::Json)
}
fn encode(value: &Value) -> Result<Vec<u8>, PrepareError> {
    let mut payload = serde_json::to_vec_pretty(value).map_err(PrepareError::Json)?;
    payload.push(b'\n');
    if payload.len() > LIMIT {
        return Err(error("proposal metadata exceeds the provisional limit"));
    }
    Ok(payload)
}
fn root_lock(path: &Path) -> Result<(OwnedFd, OwnedFd), PrepareError> {
    let root = fs::open(path, directory_flags(), Mode::empty()).map_err(phase("open registry"))?;
    let stat = fs::fstat(&root).map_err(phase("inspect registry"))?;
    let user = rustix::process::geteuid().as_raw();
    if user == 0 || stat.st_uid != user || stat.st_mode & 0o022 != 0 {
        return Err(error("registry is not owned safely by the non-root caller"));
    }
    let lock = private_regular(&root, ".lock")?;
    fs::flock(&lock, FlockOperation::NonBlockingLockExclusive).map_err(phase("lock registry"))?;
    Ok((root, lock))
}
fn snapshot(
    root: &OwnedFd,
    name: &str,
    version: &str,
) -> Result<Option<(OwnedFd, Value)>, PrepareError> {
    if !dir_name(name) || RecordedVersion::parse(version).is_err() {
        return Err(error("invalid proposal release path"));
    }
    let Some(parent) = versions_at(root, name, false)? else {
        return Ok(None);
    };
    let dir = match open_dir(&parent, version) {
        Ok(dir) => dir,
        Err(Errno::NOENT) => return Ok(None),
        Err(err) => return Err(phase("open proposal release")(err)),
    };
    let record = json_at(&dir, "release.json")?;
    if record["name"] != name || record["version"] != version {
        return Err(error("proposal release identity mismatch"));
    }
    Ok(Some((dir, record)))
}
pub(crate) fn stage_directory(
    parent: &OwnedFd,
    final_name: &str,
    record_name: &str,
    record: &Value,
    tree: &Tree,
) -> Result<(), PrepareError> {
    reject_existing(parent, final_name, "proposal or release already exists")?;
    let candidate = format!(".proposal-stage-{}", random_event_id()?);
    let mode = Mode::from_bits_retain(0o700);
    fs::mkdirat(parent, candidate.as_str(), mode)
        .map_err(phase("create private proposal stage"))?;
    let stage = open_dir(parent, &candidate).map_err(phase("open private proposal stage"))?;
    fs::fchmod(&stage, mode).map_err(phase("set private proposal stage permissions"))?;
    let package = stage_package(&stage, "package", tree).map_err(PrepareError::Stage)?;
    write_new(&stage, record_name, &encode(record)?)?;
    fs::fsync(&stage).map_err(phase("sync proposal stage"))?;
    if &read_exact_tree_at(&package).map_err(PrepareError::ReadStage)? != tree {
        return Err(error("staged proposal does not match its package"));
    }
    let from = format!("{candidate}/");
    fs::renameat_with(
        parent,
        from.as_str(),
        parent,
        final_name,
        RenameFlags::NOREPLACE,
    )
    .map_err(phase("publish proposal stage without replacement"))?;
    fs::fsync(parent).map_err(phase("sync proposal stage parent"))?;
    Ok(())
}
fn record_with_id(record: &Value, id: &str) -> Result<(), PrepareError> {
    if record["id"] != id || !proposal_name(id) {
        return Err(error("proposal record identity mismatch"));
    }
    Ok(())
}

pub fn propose(
    root: &Path,
    skill: &str,
    base_version: &str,
    actor: &Value,
    rationale: &str,
    archive: &[u8],
    source: Option<&Value>,
) -> Result<Value, PrepareError> {
    let (root, _lock) = root_lock(root)?;
    reject_existing(
        &root,
        JOURNAL,
        "registry transaction pending; recover before proposing",
    )?;
    let (_, base) = snapshot(&root, skill, base_version)?
        .ok_or_else(|| error("proposal base release not found"))?;
    let proposals = open_dir(&root, "proposals").map_err(phase("open registry proposals"))?;
    let mut count = 0;
    for entry in fs::Dir::read_from(&proposals).map_err(phase("list proposals"))? {
        let entry = entry.map_err(phase("inspect proposal name"))?;
        if entry.file_name().to_bytes().starts_with(b".") {
            continue;
        }
        let info = fs::statat(&proposals, entry.file_name(), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(phase("stat proposal directory"))?;
        if fs::FileType::from_raw_mode(info.st_mode) == fs::FileType::Directory {
            count += 1;
        }
    }
    let entropy = random_event_id()?;
    let id = format!("p{:04}-{}", count + 1, &entropy[..4]);
    let time = timestamp();
    let created = match proposal_policy::propose(
        CreateRequest {
            id: &id,
            skill,
            rationale,
            actor,
            source,
            now: &time,
            validator: "skillstore-rust-port",
        },
        &base,
        archive,
    ) {
        Ok(created) => created,
        Err(cause) => {
            if let Some(event) = cause.rejection_event() {
                let mut event = event.clone();
                event["event_id"] = Value::Null;
                audit_log::append_event(&root, &event, &time).map_err(PrepareError::Audit)?;
            }
            return Err(proposal_error(cause));
        }
    };
    stage_directory(
        &proposals,
        &id,
        "proposal.json",
        &created.proposal,
        &created.tree,
    )?;
    let mut event = created.event;
    event["event_id"] = Value::Null;
    audit_log::append_event(&root, &event, &time).map_err(PrepareError::Audit)?;
    Ok(created.proposal)
}

fn version_path(skill: &str, version: &str) -> String {
    format!("skills/{skill}/versions/{version}/release.json")
}
fn proposal_path(id: &str) -> String {
    format!("proposals/{id}/proposal.json")
}

fn verify_bound_identity(
    before: &Value,
    after: &Value,
    allowed_fields: &[&str],
) -> Result<(), PrepareError> {
    if !before.is_object() || !after.is_object() {
        return Err(error("not a proposal journal record"));
    }
    let mut current = before.clone();
    let mut proposed = after.clone();
    for key in allowed_fields {
        current
            .as_object_mut()
            .expect("checked object")
            .remove(*key);
        proposed
            .as_object_mut()
            .expect("checked object")
            .remove(*key);
    }
    if current != proposed {
        return Err(error("proposal decision modifies immutable fields"));
    }
    Ok(())
}

fn replace_record(dir: &OwnedFd, leaf: &str, new: &Value) -> Result<(), PrepareError> {
    let stage = format!(".decision-{}", random_event_id()?);
    write_new(dir, &stage, &encode(new)?)?;
    private_regular(dir, leaf)?;
    fs::renameat(dir, stage.as_str(), dir, leaf)
        .map_err(phase("replace proposal decision metadata"))?;
    fs::fsync(dir).map_err(phase("sync proposal decision metadata"))
}

fn replay(root: &OwnedFd, raw: &[u8]) -> Result<Value, PrepareError> {
    let tx = strict_json(raw).map_err(PrepareError::Json)?;
    if tx.as_object().is_none_or(|obj| obj.len() != 2) {
        return Err(error("not a supported proposal metadata journal"));
    }
    let records = tx["records"]
        .as_array()
        .filter(|rows| matches!(rows.len(), 1 | 2))
        .ok_or_else(|| error("not a supported proposal record list"))?;
    let events = tx["events"]
        .as_array()
        .filter(|events| events.len() == records.len())
        .ok_or_else(|| error("not a supported proposal event list"))?;
    if records
        .iter()
        .any(|row| row.as_object().is_none_or(|m| m.len() != 2))
    {
        return Err(error("unexpected proposal metadata journal fields"));
    }

    let after = &records[0]["data"];
    let id = after["id"]
        .as_str()
        .filter(|id| proposal_name(id))
        .ok_or_else(|| error("invalid proposal ID in journal"))?;
    let skill = after["skill"]
        .as_str()
        .filter(|name| dir_name(name))
        .ok_or_else(|| error("invalid proposal skill in journal"))?;
    if records[0]["path"] != proposal_path(id) {
        return Err(error("proposal journal path does not match its record"));
    }
    let props = open_dir(root, "proposals").map_err(phase("open replay proposals"))?;
    let dir = open_dir(&props, id).map_err(phase("open replay proposal"))?;
    let before = json_at(&dir, "proposal.json")?;
    record_with_id(&before, id)?;
    if before != *after && before["status"] != "open" {
        return Err(error("proposal no longer matches the pre-decision state"));
    }
    verify_bound_identity(&before, after, &["status", "decision"])?;

    let accepted = after["status"] == "accepted";
    if (accepted && (records.len() != 2 || after["decision"]["decision"] != "accept"))
        || (!accepted
            && (records.len() != 1
                || after["status"] != "rejected"
                || after["decision"]["decision"] != "reject"))
    {
        return Err(error(
            "proposal journal decision shape does not match its status",
        ));
    }
    let mut ids = std::collections::HashSet::new();
    for receipt in events {
        let id = receipt["event_id"]
            .as_str()
            .filter(|id| {
                id.len() == 32
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            .ok_or_else(|| error("invalid proposal journal event ID"))?;
        if !ids.insert(id) {
            return Err(error("duplicate proposal journal event ID"));
        }
    }
    let decided = &after["decision"];
    let event = events.last().expect("nonempty checked events");
    if event["action"]
        != if accepted {
            "proposal.accepted"
        } else {
            "proposal.rejected"
        }
        || event["subject"] != format!("{skill}#{id}")
        || event["actor"]["actor"] != decided["reviewer"]
        || event["details"]["note"] != decided["note"]
        || event["details"]["released_version"] != decided["released_version"]
    {
        return Err(error("proposal event disagrees with its journal"));
    }

    let result = if accepted {
        let version = decided["released_version"]
            .as_str()
            .filter(|v| Version::parse(v).is_ok())
            .ok_or_else(|| error("invalid accepted proposal version"))?;
        if records[1]["path"] != version_path(skill, version) {
            return Err(error("proposal release path does not match its journal"));
        }
        let (release_dir, pending) = snapshot(root, skill, version)?
            .ok_or_else(|| error("proposal release was not staged"))?;
        let approved = &records[1]["data"];
        let approval = &events[0];
        if approved["status"] != "reviewed"
            || approved["provenance"]["origin"]["proposal_id"] != id
            || approved["digest"] != after["digest"]
            || approval["action"] != "version.approved"
            || approval["subject"] != format!("{skill}@{version}")
            || approval["actor"] != event["actor"]
            || approval["details"]["digest"] != approved["digest"]
            || approval["details"]["note"] != decided["note"]
            || approval["details"]["proposal_id"] != id
            || approved["review"]["reviewer"] != decided["reviewer"]
            || approved["review"]["digest_reviewed"] != after["digest"]
            || (pending != *approved && pending["status"] != "pending")
        {
            return Err(error("approved release and proposal journal disagree"));
        }
        verify_bound_identity(&pending, approved, &["status", "review"])?;
        for parent in [&dir, &release_dir] {
            let package =
                open_dir(parent, "package").map_err(phase("open proposal package for replay"))?;
            let tree = read_exact_tree_at(package).map_err(PrepareError::ReadStage)?;
            if approved["digest"] != tree_digest(&tree)
                || approved["files"]
                    != serde_json::to_value(manifest(&tree)).map_err(PrepareError::Json)?
            {
                return Err(error(
                    "proposal publication package differs from its recorded identity",
                ));
            }
        }
        Some((release_dir, approved))
    } else {
        if !decided["released_version"].is_null() {
            return Err(error("rejected proposal cannot publish a release"));
        }
        None
    };
    let now = timestamp();
    for event in events {
        // Always require a real event ID so replay never duplicates receipts.
        audit_log::ensure_submission_audit(root, event, true, &now).map_err(PrepareError::Audit)?;
    }
    if let Some((release_dir, approved)) = &result {
        if json_at(release_dir, "release.json")? != **approved {
            replace_record(release_dir, "release.json", approved)?;
        }
        fs::fsync(release_dir).map_err(phase("confirm proposal release durability"))?;
    }
    if before != *after {
        replace_record(&dir, "proposal.json", after)?;
    }
    fs::fsync(&dir).map_err(phase("confirm proposal decision durability"))?;
    if journal_bytes(root, LIMIT)?.as_deref() != Some(raw) {
        return Err(error("proposal journal changed before completion"));
    }
    fs::unlinkat(root, JOURNAL, AtFlags::empty()).map_err(phase("clear proposal journal"))?;
    fs::fsync(root).map_err(phase("sync cleared proposal journal"))?;
    Ok(json!({"proposal": after, "release": result.map(|(_, approved)| approved)}))
}

pub fn recover(path: &Path) -> Result<Option<Value>, PrepareError> {
    let (root, _lock) = root_lock(path)?;
    let Some(raw) = journal_bytes(&root, LIMIT)? else {
        return Ok(None);
    };
    replay(&root, &raw).map(Some)
}

pub fn decide(
    path: &Path,
    id: &str,
    decision: &str,
    version: Option<&str>,
    actor: &Value,
    note: &str,
    changelog: Option<&str>,
) -> Result<Value, PrepareError> {
    if !proposal_name(id) {
        return Err(error("invalid proposal ID"));
    }
    let (root, _lock) = root_lock(path)?;
    reject_existing(
        &root,
        JOURNAL,
        "registry transaction pending; recover before deciding a proposal",
    )?;
    let config = json_at(&root, "store.json")?;
    let store_id = config["store_id"]
        .as_str()
        .ok_or_else(|| error("store ID is missing"))?;
    let proposals = open_dir(&root, "proposals").map_err(phase("open proposal records"))?;
    let dir = open_dir(&proposals, id).map_err(phase("open pending proposal"))?;
    let record = json_at(&dir, "proposal.json")?;
    record_with_id(&record, id)?;
    let name = record["skill"]
        .as_str()
        .filter(|name| dir_name(name))
        .ok_or_else(|| error("proposal skill is invalid"))?;
    let now = timestamp();
    let applied = proposal_policy::decide(
        DecisionRequest {
            id,
            decision,
            policy: &config["policy"],
            actor,
            note,
            version,
            changelog,
            now: &now,
            store_id,
            validator: "skillstore-rust-port",
        },
        &record,
        || {
            let package = open_dir(&dir, "package")
                .map_err(|err| ProposalError::Integrity(err.to_string()))?;
            let tree = read_exact_tree_at(package)
                .map_err(|err| ProposalError::Integrity(err.to_string()))?;
            let existing = snapshot(&root, name, version.unwrap_or(""))
                .map_err(|err| ProposalError::Integrity(err.to_string()))?
                .map(|(_, record)| record);
            Ok(AcceptInput { tree, existing })
        },
    )
    .map_err(proposal_error)?;

    let mut records = vec![json!({"path": proposal_path(id), "data": applied.proposal})];
    if let Some(release) = applied.publication {
        let version = version.ok_or_else(|| error("approval does not identify a release"))?;
        let parent = versions_at(&root, name, true)?
            .ok_or_else(|| error("could not open proposal release parent"))?;
        if let Some(pending) = release.pending {
            stage_directory(&parent, version, "release.json", &pending, &release.tree)?;
        }
        records.push(json!({"path": version_path(name, version), "data": release.reviewed}));
    }
    let events = applied
        .events
        .into_iter()
        .map(|mut event| {
            event["event_id"] = json!(random_event_id()?);
            Ok(event)
        })
        .collect::<Result<Vec<_>, PrepareError>>()?;
    let raw = encode(&json!({"events": events, "records": records}))?;
    let temp = format!(".proposal-journal-{}", random_event_id()?);
    write_new(&root, &temp, &raw)?;
    fs::renameat_with(&root, temp.as_str(), &root, JOURNAL, RenameFlags::NOREPLACE)
        .map_err(phase("admit proposal journal without replacement"))?;
    fs::fsync(&root).map_err(|e| PrepareError::PublishedButNotSynced(e.into()))?;
    replay(&root, &raw)
}
