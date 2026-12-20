//! Explicit adoption of one verified external restore, with no registry write.

use super::{
    capture, check_source, digest_valid, discovery, history, name_valid, persist, registry,
    require_agent, validate_snapshot, Config, Result, State, MAX_REVISION,
};
use crate::package;
use rustix::fd::AsFd;
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    name: String,
    previous_revision: u64,
    source_revision: u64,
    revision: u64,
    digest: String,
}

impl Request {
    pub(super) fn valid(&self) -> bool {
        name_valid(&self.name)
            && digest_valid(&self.digest)
            && self.source_revision > 0
            && self.source_revision < self.previous_revision
            && self.revision <= MAX_REVISION
            && self.revision.checked_sub(1) == Some(self.previous_revision)
    }
}

pub(super) fn run(
    config: &Config,
    state: &mut State,
    directory: &impl AsFd,
    request: &Request,
) -> Result<Value> {
    let name = request.name.as_str();
    let entry = state.skills.get(name).ok_or("resume-not-enrolled")?;
    let discovered = state
        .discovery
        .as_ref()
        .filter(|ledger| ledger.enrolled(name));
    let relative;
    let expected = match config.skills.get(name) {
        Some(policy) => {
            relative = policy.path.clone().unwrap_or_else(|| name.to_owned());
            policy.expected_revision
        }
        None if config.discovery.is_some() && discovered.is_some() => {
            relative = discovered.unwrap().enrollment_path(name);
            0
        }
        None => return Err("resume-not-enrolled"),
    };
    if let Some(ledger) = discovered {
        if relative != ledger.enrollment_path(name) {
            return Err("discovery-path-mismatch");
        }
        discovery::verify(&config.root, config.discovery.as_ref(), ledger)?;
    }
    if expected != entry.initial_revision {
        return Err("baseline-changed");
    }
    if entry.reviews.values().any(|intent| intent.ticket.is_none()) {
        return Err("resume-unresolved-work");
    }
    let already =
        entry.revision == request.revision && entry.digest.as_deref() == Some(&request.digest);
    if !already && (entry.revision != request.previous_revision || entry.digest.is_none()) {
        return Err("resume-journal-mismatch");
    }
    let client = registry(config)?;
    require_agent(&client)?;
    let owner = &config.owner;
    let rows = history(&client, owner, name, None)?;
    let head = rows
        .first()
        .filter(|row| row.revision == request.revision && row.digest == request.digest)
        .ok_or("resume-head-mismatch")?;
    if !already
        && !rows.get(1).is_some_and(|row| {
            row.revision == request.previous_revision
                && entry.digest.as_deref() == Some(&row.digest)
        })
    {
        return Err("resume-journal-mismatch");
    }
    let older;
    let source = if let Some(row) = rows
        .iter()
        .find(|row| row.revision == request.source_revision)
    {
        Some(row)
    } else {
        older = history(&client, owner, name, Some(request.source_revision + 1))?;
        older.first()
    };
    if !source
        .is_some_and(|row| row.revision == request.source_revision && row.digest == request.digest)
    {
        return Err("resume-source-mismatch");
    }
    if entry
        .candidates()
        .any(|intent| intent.revision != request.revision || intent.digest == request.digest)
    {
        return Err("resume-unresolved-work");
    }
    let root = config.root.join("skills");
    let hermes = config.scope == "hermes-profile";
    let path = check_source(&root, &relative, hermes)?;
    let tree = capture(&path)?;
    if package::tree_digest(&tree) != request.digest {
        return Err("resume-local-mismatch");
    }
    validate_snapshot(&tree, name)?;
    if history(&client, owner, name, None)?.first() != Some(head) {
        return Err("resume-head-mismatch");
    }
    if let Some(ledger) = discovered {
        discovery::verify(&config.root, config.discovery.as_ref(), ledger)?;
    }
    let path = check_source(&root, &relative, hermes)?;
    if package::tree_digest(&capture(&path)?) != request.digest {
        return Err("resume-local-mismatch");
    }
    if !already {
        let entry = state.skills.get_mut(name).unwrap();
        // The verified restore now occupies the CAS revision of every pending save.
        entry.revision = request.revision;
        entry.digest = Some(request.digest.clone());
        entry.save = None;
        entry.save_alternates.clear();
        state.schema = state.current_schema();
        persist(directory, state)?;
    }
    Ok(
        json!({"resume": {"status": if already { "already-resumed" } else { "resumed" },
        "name": name, "revision": request.revision, "digest": request.digest}}),
    )
}
