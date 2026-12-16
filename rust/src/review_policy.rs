//! Pure Python-compatible review and withdrawal policy transitions.
//!
//! The caller is responsible for loading the exact release under the registry
//! writer lock, supplying a verified local package read for approval, and
//! committing the returned record and audit event as one transaction.

use crate::{
    package::{verify_digest, Tree},
    validation::{self, Report},
};
use serde_json::{json, Value};
use std::{error::Error, fmt};

#[derive(Debug, PartialEq)]
pub struct Transition {
    pub release: Value,
    pub event: Value,
}

#[derive(Debug)]
pub enum ReviewError {
    Usage(&'static str),
    Conflict(String),
    Permission(String),
    InvalidRecord(&'static str),
    Integrity(String),
    Validation(Report),
}

impl fmt::Display for ReviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) | Self::InvalidRecord(message) => f.write_str(message),
            Self::Conflict(message) | Self::Permission(message) | Self::Integrity(message) => {
                f.write_str(message)
            }
            Self::Validation(report) => {
                write!(f, "package failed validation: {}", report.errors.join("; "))
            }
        }
    }
}
impl Error for ReviewError {}

fn key<'a>(object: &'a Value, name: &str, what: &'static str) -> Result<&'a str, ReviewError> {
    object
        .get(name)
        .and_then(Value::as_str)
        .ok_or(ReviewError::InvalidRecord(what))
}

fn actor_name(actor: &Value) -> Result<&str, ReviewError> {
    key(actor, "actor", "invalid declared actor")
}

fn authenticated(actor: &Value) -> Result<bool, ReviewError> {
    match actor.get("authenticated") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(ReviewError::InvalidRecord(
            "invalid declared actor authentication",
        )),
    }
}

fn optional_permission(policy: &Value, field: &str) -> Result<bool, ReviewError> {
    match policy.get(field) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(ReviewError::InvalidRecord("invalid reviewer policy flag")),
    }
}

fn is_reviewer(policy: &Value, who: &str) -> Result<bool, ReviewError> {
    let reviewers = policy
        .get("reviewers")
        .and_then(Value::as_array)
        .ok_or(ReviewError::InvalidRecord("invalid reviewer policy list"))?;
    if !reviewers.iter().all(Value::is_string) {
        return Err(ReviewError::InvalidRecord("invalid reviewer policy list"));
    }
    Ok(reviewers
        .iter()
        .any(|reviewer| reviewer.as_str() == Some(who)))
}

fn python_repr(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut output = String::new();
    output.push(quote);
    for ch in value.chars() {
        match ch {
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            ch if ch == quote => {
                output.push('\\');
                output.push(ch);
            }
            ch if ch.is_ascii_control() => output.push_str(&format!("\\x{:02x}", u32::from(ch))),
            ch => output.push(ch),
        }
    }
    output.push(quote);
    output
}

fn release_fields(release: &Value) -> Result<(&str, &str, &str), ReviewError> {
    Ok((
        key(release, "name", "release name is absent or invalid")?,
        key(release, "version", "release version is absent or invalid")?,
        key(release, "status", "release status is absent or invalid")?,
    ))
}

/// Validate policy before invoking the loader; rejection never invokes it.
/// The loader must use the caller's locked, descriptor-relative package read.
pub fn review(
    release: &Value,
    policy: &Value,
    actor: &Value,
    decision: &str,
    note: &str,
    now: &str,
    load_tree: impl FnOnce() -> Result<Tree, ReviewError>,
) -> Result<Transition, ReviewError> {
    if !matches!(decision, "approve" | "reject") {
        return Err(ReviewError::Usage("decision must be 'approve' or 'reject'"));
    }
    let (name, version, status) = release_fields(release)?;
    let subject = format!("{name}@{version}");
    if status != "pending" {
        return Err(ReviewError::Conflict(format!(
            "{subject} is {status}, not pending review"
        )));
    }
    let reviewer = actor_name(actor)?;
    if !is_reviewer(policy, reviewer)? {
        return Err(ReviewError::Permission(format!(
            "{} is not a reviewer for this store; reviewing {subject} needs an authorised reviewer",
            python_repr(reviewer)
        )));
    }
    let kind = actor.get("kind").unwrap_or(&Value::Null);
    if !(kind.is_null() || kind.is_string()) {
        return Err(ReviewError::InvalidRecord("invalid declared actor kind"));
    }
    if kind.as_str() == Some("agent") && !optional_permission(policy, "allow_agent_review")? {
        return Err(ReviewError::Permission(format!(
            "agents may not review in this store; reviewing {subject} needs a human reviewer"
        )));
    }
    let submitted = key(
        &release["provenance"]["submitted_by"],
        "actor",
        "invalid submitting actor",
    )?;
    if reviewer == submitted && !optional_permission(policy, "allow_self_review")? {
        return Err(ReviewError::Permission(format!(
            "{} submitted this content and cannot also review it",
            python_repr(reviewer)
        )));
    }
    let digest = key(release, "digest", "release digest is absent or invalid")?;
    if decision == "approve" {
        let tree = load_tree()?;
        verify_digest(&tree, digest, &subject)
            .map_err(|err| ReviewError::Integrity(err.to_string()))?;
        let report = validation::validate(
            tree.iter().map(|(name, file)| (name.as_str(), file)),
            Some(name),
        );
        if !report.ok {
            return Err(ReviewError::Validation(report));
        }
    }
    let mut updated = release.clone();
    let (status, action) = if decision == "approve" {
        ("reviewed", "version.approved")
    } else {
        ("rejected", "version.rejected")
    };
    updated["status"] = status.into();
    updated["review"] = json!({
        "decision": decision, "reviewer": reviewer, "reviewer_kind": kind,
        "authenticated": authenticated(actor)?, "reviewed_at": now, "note": note, "digest_reviewed": digest,
    });
    Ok(Transition {
        release: updated,
        event: json!({"actor":actor,"action":action,"subject":subject,"details":{"digest":digest,"note":note}}),
    })
}

/// Withdrawal requires membership in the reviewer list, not the additional
/// approval gates (Python intentionally allows an eligible agent/self to withdraw).
pub fn withdraw(
    release: &Value,
    policy: &Value,
    actor: &Value,
    reason: &str,
    now: &str,
) -> Result<Transition, ReviewError> {
    if reason.is_empty() {
        return Err(ReviewError::Usage(
            "a reason is required to withdraw a version",
        ));
    }
    let (name, version, status) = release_fields(release)?;
    let subject = format!("{name}@{version}");
    if status != "reviewed" {
        return Err(ReviewError::Conflict(format!(
            "{subject} is {status}; only reviewed versions can be withdrawn"
        )));
    }
    let reviewer = actor_name(actor)?;
    if !is_reviewer(policy, reviewer)? {
        return Err(ReviewError::Permission(format!(
            "{} is not a reviewer for this store",
            python_repr(reviewer)
        )));
    }
    let digest = key(release, "digest", "release digest is absent or invalid")?;
    let mut updated = release.clone();
    updated["status"] = "withdrawn".into();
    updated["withdrawal"] = json!({"by":reviewer,"at":now,"reason":reason});
    Ok(Transition {
        release: updated,
        event: json!({"actor":actor,"action":"version.withdrawn","subject":subject,"details":{"digest":digest,"reason":reason}}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::{tree_digest, File};

    const NOW: &str = "2026-12-16T18:00:00Z";

    fn tree() -> Tree {
        Tree::from([(
            "SKILL.md".into(),
            File {
                content: b"---\nname: demo\ndescription: Plain fixture\n---\nHello.\n".to_vec(),
                executable: false,
            },
        )])
    }

    fn candidate() -> Value {
        json!({"name":"demo","version":"1.0.0","status":"pending","digest":tree_digest(&tree()),
            "provenance":{"submitted_by":{"actor":"withdrawer","kind":"human","authenticated":false}},
            "unknown":["keep"]})
    }

    fn policy() -> Value {
        json!({"reviewers":["reviewer","withdrawer"],"allow_self_review":false,"allow_agent_review":false})
    }

    #[test]
    fn python_oracle_approval_and_agent_self_withdrawal() {
        let actor = json!({"actor":"reviewer","kind":"human","authenticated":true});
        let approved = review(
            &candidate(),
            &policy(),
            &actor,
            "approve",
            "Looks good",
            NOW,
            || Ok(tree()),
        )
        .unwrap();
        let expected: Value = serde_json::from_str(r#"{"release":{"name":"demo","version":"1.0.0","status":"reviewed","digest":"sha256:cfafaee5eb8a5c0de376078acbda9579cde8e2613413c9aa9dcce708712f8f05","provenance":{"submitted_by":{"actor":"withdrawer","kind":"human","authenticated":false}},"unknown":["keep"],"review":{"decision":"approve","reviewer":"reviewer","reviewer_kind":"human","authenticated":true,"reviewed_at":"2026-12-16T18:00:00Z","note":"Looks good","digest_reviewed":"sha256:cfafaee5eb8a5c0de376078acbda9579cde8e2613413c9aa9dcce708712f8f05"}},"event":{"actor":{"actor":"reviewer","kind":"human","authenticated":true},"action":"version.approved","subject":"demo@1.0.0","details":{"digest":"sha256:cfafaee5eb8a5c0de376078acbda9579cde8e2613413c9aa9dcce708712f8f05","note":"Looks good"}}}"#).unwrap();
        assert_eq!(approved.release, expected["release"]);
        assert_eq!(approved.event, expected["event"]);
        let withdrawn = withdraw(
            &approved.release,
            &policy(),
            &json!({"actor":"withdrawer","kind":"agent","authenticated":false}),
            "  ",
            NOW,
        )
        .unwrap();
        let expected: Value = serde_json::from_str(r#"{"release":{"name":"demo","version":"1.0.0","status":"withdrawn","digest":"sha256:cfafaee5eb8a5c0de376078acbda9579cde8e2613413c9aa9dcce708712f8f05","provenance":{"submitted_by":{"actor":"withdrawer","kind":"human","authenticated":false}},"unknown":["keep"],"review":{"decision":"approve","reviewer":"reviewer","reviewer_kind":"human","authenticated":true,"reviewed_at":"2026-12-16T18:00:00Z","note":"Looks good","digest_reviewed":"sha256:cfafaee5eb8a5c0de376078acbda9579cde8e2613413c9aa9dcce708712f8f05"},"withdrawal":{"by":"withdrawer","at":"2026-12-16T18:00:00Z","reason":"  "}},"event":{"actor":{"actor":"withdrawer","kind":"agent","authenticated":false},"action":"version.withdrawn","subject":"demo@1.0.0","details":{"digest":"sha256:cfafaee5eb8a5c0de376078acbda9579cde8e2613413c9aa9dcce708712f8f05","reason":"  "}}}"#).unwrap();
        assert_eq!(withdrawn.release, expected["release"]);
        assert_eq!(withdrawn.event, expected["event"]);
    }

    #[test]
    fn denial_and_reject_do_not_read_package() {
        for actor in [
            json!({"actor":"unlisted","kind":"human"}),
            json!({"actor":"reviewer","kind":"agent"}),
            json!({"actor":"withdrawer","kind":"human"}),
        ] {
            assert!(matches!(
                review(
                    &candidate(),
                    &policy(),
                    &actor,
                    "approve",
                    "",
                    NOW,
                    || panic!("must check permissions before opening package")
                ),
                Err(ReviewError::Permission(_))
            ));
        }
        let actor = json!({"actor":"reviewer","kind":"human"});
        let result = review(&candidate(), &policy(), &actor, "reject", "", NOW, || {
            panic!("rejection must not load package")
        })
        .unwrap();
        assert_eq!(result.release["status"], "rejected");
        assert_eq!(result.release["review"]["authenticated"], false);
    }

    #[test]
    fn approval_revalidates_digest_then_name() {
        let actor = json!({"actor":"reviewer","kind":"human"});
        let mut files = tree();
        files.get_mut("SKILL.md").unwrap().content =
            b"---\nname: another\ndescription: Plain fixture\n---\nHello.\n".to_vec();
        let mut release = candidate();
        assert!(matches!(
            review(&release, &policy(), &actor, "approve", "", NOW, || Ok(
                files.clone()
            )),
            Err(ReviewError::Integrity(_))
        ));
        release["digest"] = tree_digest(&files).into();
        assert!(matches!(
            review(&release, &policy(), &actor, "approve", "", NOW, || Ok(
                files
            )),
            Err(ReviewError::Validation(_))
        ));
    }
}
