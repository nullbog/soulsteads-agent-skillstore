//! Bridge private tracked review decisions to the shared registry while holding
//! the locks in Python's order (SQLite transaction, then registry). The exact
//! global ticket origin and deterministic receipt allow retry after SQL failure.

use crate::{
    access_tokens::Actor,
    audit_log::{self, strict_json},
    package::{manifest, tree_digest},
    proposal_store::stage_directory,
    submission::{
        directory_flags, open_dir, phase, private_regular, read_bounded, reject_existing,
        timestamp, versions_at,
    },
    tracked_decision::{self, DecisionError, DecisionRequest, Resolution, ReviewPolicy},
    tracked_schema::Submission,
};
use rustix::fs::{self, FlockOperation, Mode};
use rustix::io::Errno;
use serde_json::{json, Value};
use std::path::Path;

fn global(error: impl ToString) -> DecisionError {
    DecisionError::Global(error.to_string())
}

fn config_at(root: &rustix::fd::OwnedFd) -> Result<Value, DecisionError> {
    let fd = private_regular(root, "store.json").map_err(global)?;
    strict_json(&read_bounded(fd, 64 * 1024).map_err(global)?).map_err(global)
}

pub fn decide(
    path: &Path,
    actor: &Actor,
    id: &str,
    decision: &str,
    note: &str,
) -> Result<Submission, DecisionError> {
    if !actor.authenticated || actor.kind != "human" {
        return Err(DecisionError::Permission(
            "a designated human reviewer is required",
        ));
    }
    let root = fs::open(path, directory_flags(), Mode::empty()).map_err(global)?;
    let uid = rustix::process::geteuid().as_raw();
    let info = fs::fstat(&root).map_err(global)?;
    if uid == 0 || info.st_uid != uid || info.st_mode & 0o022 != 0 {
        return Err(DecisionError::Permission(
            "registry must be caller-owned and not writable by others",
        ));
    }
    let current_time = timestamp();
    tracked_decision::decide(
        path,
        DecisionRequest {
            id,
            decision,
            note,
            reviewer: &actor.actor,
            reviewer_kind: &actor.kind,
            now: &current_time,
        },
        || {
            // Read one bounded atomic config snapshot. The same check is run
            // again by resolve after the global lock has been acquired.
            let info = config_at(&root)?;
            let allowed = info["policy"]["reviewers"]
                .as_array()
                .is_some_and(|reviewers| reviewers.iter().any(|reviewer| *reviewer == actor.actor));
            if !allowed {
                return Err(DecisionError::Permission(
                    "a designated human reviewer is required",
                ));
            }
            let allow_self_review = match info["policy"].get("allow_self_review") {
                Some(Value::Bool(flag)) => *flag,
                None | Some(Value::Null) => false,
                _ => return Err(DecisionError::Integrity("invalid registry reviewer policy")),
            };
            Ok(ReviewPolicy { allow_self_review })
        },
        |context| {
            let lock = private_regular(&root, ".lock").map_err(global)?;
            let _lock = crate::platform::FlockGuard::acquire(
                lock,
                FlockOperation::NonBlockingLockExclusive,
            )
            .map_err(phase("lock global registry for tracked decision"))
            .map_err(global)?;
            reject_existing(
                &root,
                ".transaction.json",
                "global registry transaction pending",
            )
            .map_err(global)?;
            let row = context.submission().clone();
            let previous = match versions_at(&root, &row.name, false).map_err(global)? {
                Some(parent) => match open_dir(&parent, &row.version) {
                    Ok(dir) => {
                        let bytes = read_bounded(
                            private_regular(&dir, "release.json").map_err(global)?,
                            4 * 1024 * 1024,
                        )
                        .map_err(global)?;
                        let record = strict_json(&bytes).map_err(global)?;
                        if record["name"] != row.name || record["version"] != row.version {
                            return Err(DecisionError::Integrity(
                                "global release record identity mismatch",
                            ));
                        }
                        Some(record)
                    }
                    Err(Errno::NOENT) => None,
                    Err(err) => return Err(global(err)),
                },
                None => None,
            };
            match context.resolve(previous.as_ref())? {
                Resolution::Rejected => return Ok(()),
                Resolution::Existing => {}
                Resolution::Publish(publication) => {
                    let info = config_at(&root)?;
                    let store_id = info["store_id"]
                        .as_str()
                        .ok_or(DecisionError::Integrity("registry store id is missing"))?;
                    if info["format"].as_u64() != Some(1) {
                        return Err(DecisionError::Integrity(
                            "unrecognized registry metadata format",
                        ));
                    }
                    if tree_digest(&publication.files) != row.digest {
                        return Err(DecisionError::Integrity(
                            "tracked publication digest differs from the ticket",
                        ));
                    }
                    let mut validation =
                        serde_json::to_value(publication.report).map_err(global)?;
                    validation["validated_at"] = json!(current_time);
                    validation["validator"] = json!("skillstore-rust-port");
                    let record = json!({
                        "name": row.name, "version": row.version, "status": "reviewed",
                        "description": validation["description"], "digest": row.digest,
                        "files": manifest(&publication.files), "changelog": "",
                        "provenance": {"store_id": store_id, "submitted_by": publication.submitter,
                            "submitted_at": current_time, "source": publication.source, "origin": publication.origin},
                        "validation": validation, "review": publication.review, "withdrawal": null,
                    });
                    let parent = versions_at(&root, &row.name, true).map_err(global)?.ok_or(
                        DecisionError::Integrity("could not open tracked release parent"),
                    )?;
                    stage_directory(
                        &parent,
                        &row.version,
                        "release.json",
                        &record,
                        &publication.files,
                    )
                    .map_err(global)?;
                }
            }
            // Exact stable ID shared by Python and Rust; if the SQLite commit
            // fails after publication, identical retry reuses this receipt.
            let event = json!({
                "event_id": context.audit_id(), "actor": {"actor": actor.actor, "kind": actor.kind, "authenticated": true},
                "action": "version.approved", "subject": format!("{}@{}", row.name, row.version),
                "details": {"digest": row.digest, "note": note, "source": "tracked_submission"},
            });
            audit_log::ensure_submission_audit(&root, &event, true, &current_time)
                .map_err(global)?;
            Ok(())
        },
    )
}
