//! In-memory proposal lifecycle compatible with the Python registry record shape.
//!
//! The caller resolves the exact base and proposal via descriptor-safe reads,
//! picks a fresh proposal ID under its mutation lock, and owns all filesystem,
//! audit append and journal operations. An accepted proposal is never installed.
//! These functions make no writes and do not generate IDs or timestamps.

use crate::{
    diff::diff_trees,
    package::{self, Tree},
    recorded_version::RecordedVersion,
    validation::{self, Report},
    version::{Version, VersionError},
};
use serde_json::{json, Value};
use std::{error, fmt};

#[derive(Debug)]
pub enum ProposalError {
    Usage(&'static str),
    Version(VersionError),
    InvalidRecord(&'static str),
    NotReviewed(String),
    Permission(String),
    Conflict(String),
    Integrity(String),
    Package {
        detail: String,
        rejection_event: Value,
    },
    Validation {
        report: Report,
        rejection_event: Option<Value>,
    },
}

impl fmt::Display for ProposalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) | Self::InvalidRecord(message) => f.write_str(message),
            Self::Version(error) => write!(f, "{error}"),
            Self::Conflict(message)
            | Self::Integrity(message)
            | Self::NotReviewed(message)
            | Self::Permission(message) => f.write_str(message),
            Self::Package { detail, .. } => f.write_str(detail),
            Self::Validation { report, .. } => {
                write!(f, "package failed validation: {}", report.errors.join("; "))
            }
        }
    }
}
impl error::Error for ProposalError {}

impl ProposalError {
    /// Python records failed package/validation on propose, but not on accept.
    pub fn rejection_event(&self) -> Option<&Value> {
        match self {
            Self::Package {
                rejection_event, ..
            } => Some(rejection_event),
            Self::Validation {
                rejection_event, ..
            } => rejection_event.as_ref(),
            _ => None,
        }
    }
}

pub struct CreateRequest<'a> {
    pub id: &'a str,
    pub skill: &'a str,
    pub rationale: &'a str,
    pub actor: &'a Value,
    pub source: Option<&'a Value>,
    pub now: &'a str,
    pub validator: &'a str,
}

#[derive(Debug)]
pub struct Creation {
    pub proposal: Value,
    pub event: Value,
    pub tree: Tree,
}

pub struct DecisionRequest<'a> {
    pub id: &'a str,
    pub decision: &'a str,
    /// The review policy object, not the outer store.json.
    pub policy: &'a Value,
    pub actor: &'a Value,
    pub note: &'a str,
    pub version: Option<&'a str>,
    pub changelog: Option<&'a str>,
    pub now: &'a str,
    pub store_id: &'a str,
    pub validator: &'a str,
}

pub struct AcceptInput {
    pub tree: Tree,
    /// Exact target release already present, if any; not a latest selection.
    pub existing: Option<Value>,
}

#[derive(Debug)]
pub struct Publication {
    pub tree: Tree,
    /// The ordinary pending record to stage first, if this is a new version.
    /// For an exact pending same-proposal retry, staging must not replace it.
    pub pending: Option<Value>,
    pub reviewed: Value,
}

#[derive(Debug)]
pub struct Decision {
    pub proposal: Value,
    pub publication: Option<Publication>,
    /// For accept, version approval precedes proposal acceptance. The caller
    /// supplies unique IDs and durable ordering via its metadata journal.
    pub events: Vec<Value>,
}

fn key<'a>(value: &'a Value, name: &str, what: &'static str) -> Result<&'a str, ProposalError> {
    value
        .get(name)
        .and_then(Value::as_str)
        .ok_or(ProposalError::InvalidRecord(what))
}

fn bool_field(value: &Value, name: &str) -> Result<bool, ProposalError> {
    match value.get(name) {
        Some(Value::Bool(value)) => Ok(*value),
        Some(Value::Null) | None => Ok(false),
        Some(_) => Err(ProposalError::InvalidRecord("invalid actor or policy flag")),
    }
}

fn nullable_string<'a>(value: &'a Value, field: &str) -> Result<&'a Value, ProposalError> {
    let selected = value.get(field).unwrap_or(&Value::Null);
    match selected {
        Value::Null | Value::String(_) => Ok(selected),
        _ => Err(ProposalError::InvalidRecord("invalid declared actor")),
    }
}

fn actor_fields(actor: &Value) -> Result<Value, ProposalError> {
    if !actor.is_object() {
        return Err(ProposalError::InvalidRecord("invalid declared actor"));
    }
    Ok(json!({
        "actor": nullable_string(actor, "actor")?,
        "kind": nullable_string(actor, "kind")?,
        "authenticated": bool_field(actor, "authenticated")?,
    }))
}

fn source_value(source: Option<&Value>) -> Result<Value, ProposalError> {
    match source {
        None | Some(Value::Null) => Ok(json!({"type":"unspecified"})),
        Some(Value::Object(fields)) if fields.is_empty() => Ok(json!({"type":"unspecified"})),
        Some(value @ Value::Object(_)) => Ok(value.clone()),
        _ => Err(ProposalError::InvalidRecord(
            "invalid proposal source object",
        )),
    }
}

fn validated(report: &Report, now: &str, validator: &str) -> Value {
    let mut result = serde_json::to_value(report).expect("report is JSON");
    result["validated_at"] = json!(now);
    result["validator"] = json!(validator);
    result
}

fn event(actor: &Value, action: &str, subject: &str, details: Value) -> Value {
    json!({"actor": actor, "action": action, "subject": subject, "details": details})
}

fn rejected(actor: &Value, skill: &str, errors: &[String]) -> Value {
    event(
        actor,
        "proposal.submit_rejected",
        skill,
        json!({"errors": errors}),
    )
}

fn native_id(id: &str) -> bool {
    let Some((sequence, suffix)) = id.strip_prefix('p').and_then(|id| id.split_once('-')) else {
        return false;
    };
    sequence.len() >= 4
        && sequence.bytes().all(|b| b.is_ascii_digit())
        && sequence.bytes().any(|b| b != b'0')
        && suffix.len() == 4
        && suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().any(char::is_alphanumeric)
        && id.chars().all(|c| c == '-' || c.is_alphanumeric())
}

/// Record a candidate for an existing reviewed (or later withdrawn) release.
/// The proposed tree's digest must differ, including executable-mode changes.
pub fn propose(
    request: CreateRequest<'_>,
    base: &Value,
    archive: &[u8],
) -> Result<Creation, ProposalError> {
    let rationale = request
        .rationale
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, '\u{001c}'..='\u{001f}'));
    if rationale.is_empty() {
        return Err(ProposalError::Usage(
            "a rationale is required for a proposal",
        ));
    }
    let base_version = key(base, "version", "base release version is absent or invalid")?;
    let status = key(base, "status", "base release status is absent or invalid")?;
    if !matches!(status, "reviewed" | "withdrawn") {
        return Err(ProposalError::NotReviewed(format!(
            "proposals must build on a reviewed version; {}@{base_version} is {status}",
            request.skill,
        )));
    }
    RecordedVersion::parse(base_version).map_err(ProposalError::Version)?;
    if base.get("name").and_then(Value::as_str) != Some(request.skill) {
        return Err(ProposalError::InvalidRecord(
            "base release has the wrong skill",
        ));
    }
    let base_digest = key(base, "digest", "base release digest is absent or invalid")?;
    let (tree, paths) = package::unpack_ordered(archive).map_err(|error| {
        let detail = error.to_string();
        let rejection_event = rejected(request.actor, request.skill, std::slice::from_ref(&detail));
        ProposalError::Package {
            detail,
            rejection_event,
        }
    })?;
    let report = validation::validate(
        paths.iter().map(|path| (path.as_str(), &tree[path])),
        Some(request.skill),
    );
    if !report.ok {
        let rejection_event = Some(rejected(request.actor, request.skill, &report.errors));
        return Err(ProposalError::Validation {
            report,
            rejection_event,
        });
    }
    let digest = package::tree_digest(&tree);
    if digest == base_digest {
        return Err(ProposalError::Conflict(format!(
            "proposal is identical to {}@{base_version}; nothing to propose",
            request.skill,
        )));
    }
    if !native_id(request.id) {
        return Err(ProposalError::Usage("invalid new proposal id"));
    }
    let proposal = json!({
        "id": request.id, "skill": request.skill, "base_version": base_version,
        "base_digest": base_digest, "status": "open", "rationale": rationale, "digest": digest,
        "files": package::manifest(&tree), "submitted_by": actor_fields(request.actor)?,
        "submitted_at": request.now, "source": source_value(request.source)?,
        "validation": validated(&report, request.now, request.validator), "decision": null,
    });
    let event = event(
        request.actor,
        "proposal.submitted",
        &format!("{}#{}", request.skill, request.id),
        json!({"digest": digest, "base_version": base_version}),
    );
    Ok(Creation {
        proposal,
        event,
        tree,
    })
}

/// Build the exact proposal diff without touching either tree on disk.
/// The verified selection must match the base digest retained in the proposal.
pub fn proposal_diff(
    proposal: &Value,
    base: &Tree,
    proposed: &Tree,
) -> Result<Value, ProposalError> {
    let id = key(proposal, "id", "proposal id is absent or invalid")?;
    let skill = key(proposal, "skill", "proposal skill is absent or invalid")?;
    let version = key(
        proposal,
        "base_version",
        "proposal base version is absent or invalid",
    )?;
    RecordedVersion::parse(version).map_err(ProposalError::Version)?;
    let base_digest = key(
        proposal,
        "base_digest",
        "proposal base digest is absent or invalid",
    )?;
    let digest = key(proposal, "digest", "proposal digest is absent or invalid")?;
    let old = format!("{skill}@{version}");
    let new = format!("proposal-{id}");
    package::verify_digest(base, base_digest, &old)
        .map_err(|e| ProposalError::Integrity(e.to_string()))?;
    package::verify_digest(proposed, digest, &format!("proposal {id}"))
        .map_err(|e| ProposalError::Integrity(e.to_string()))?;
    let mut result =
        serde_json::to_value(diff_trees(base, proposed, &old, &new)).expect("diff report is JSON");
    result["id"] = json!(id);
    result["skill"] = json!(skill);
    result["base_version"] = json!(version);
    Ok(result)
}

fn quoted(value: &str) -> String {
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

fn reviewer<'a>(req: &DecisionRequest<'a>, proposal: &Value) -> Result<&'a str, ProposalError> {
    let who = key(req.actor, "actor", "invalid declared reviewer")?;
    let reviewers = req.policy["reviewers"]
        .as_array()
        .filter(|list| list.iter().all(Value::is_string))
        .ok_or(ProposalError::InvalidRecord("invalid reviewer policy list"))?;
    if !reviewers
        .iter()
        .any(|reviewer| reviewer.as_str() == Some(who))
    {
        return Err(ProposalError::Permission(format!(
            "{} is not a reviewer for this store; deciding proposal {} needs an authorised reviewer",
            quoted(who), req.id,
        )));
    }
    let kind = nullable_string(req.actor, "kind")?;
    if kind.as_str() == Some("agent") && !bool_field(req.policy, "allow_agent_review")? {
        return Err(ProposalError::Permission(format!(
            "agents may not review in this store; deciding proposal {} needs a human reviewer",
            req.id,
        )));
    }
    let submitter = nullable_string(&proposal["submitted_by"], "actor")?;
    if submitter.as_str() == Some(who) && !bool_field(req.policy, "allow_self_review")? {
        return Err(ProposalError::Permission(format!(
            "{} submitted this content and cannot also review it",
            quoted(who),
        )));
    }
    Ok(who)
}

/// Decide an open proposal. Rejection never invokes the loader. Acceptance
/// strictly validates the requested spelling and the package again before
/// returning the reviewed release and audit events for a durable commit.
pub fn decide(
    req: DecisionRequest<'_>,
    proposal: &Value,
    load: impl FnOnce() -> Result<AcceptInput, ProposalError>,
) -> Result<Decision, ProposalError> {
    if !matches!(req.decision, "accept" | "reject") {
        return Err(ProposalError::Usage(
            "decision must be 'accept' or 'reject'",
        ));
    }
    if !valid_id(req.id) {
        return Err(ProposalError::Usage("invalid proposal id"));
    }
    if key(proposal, "id", "proposal id is absent or invalid")? != req.id {
        return Err(ProposalError::InvalidRecord(
            "loaded proposal has the wrong id",
        ));
    }
    let status = key(proposal, "status", "proposal status is absent or invalid")?;
    if status != "open" {
        return Err(ProposalError::Conflict(format!(
            "proposal {} is already {status}",
            req.id,
        )));
    }
    if !proposal["submitted_by"].is_object() {
        return Err(ProposalError::InvalidRecord("invalid proposal submitter"));
    }
    let reviewer = reviewer(&req, proposal)?;
    let skill = key(proposal, "skill", "proposal skill is absent or invalid")?;
    let mut events = Vec::new();
    let mut release_version = None;
    let publication = if req.decision == "accept" {
        let version =
            req.version
                .filter(|version| !version.is_empty())
                .ok_or(ProposalError::Usage(
                    "accepting a proposal requires the version to publish it as",
                ))?;
        Version::parse(version).map_err(ProposalError::Version)?;
        let AcceptInput { tree, existing } = load()?;
        let digest = key(proposal, "digest", "proposal digest is absent or invalid")?;
        package::verify_digest(&tree, digest, &format!("proposal {}", req.id))
            .map_err(|e| ProposalError::Integrity(e.to_string()))?;
        let report = validation::validate(
            tree.iter().map(|(path, file)| (path.as_str(), file)),
            Some(skill),
        );
        if !report.ok {
            return Err(ProposalError::Validation {
                report,
                rejection_event: None,
            });
        }
        let review = json!({
            "decision": "approve", "reviewer": reviewer, "reviewer_kind": nullable_string(req.actor, "kind")?,
            "authenticated": bool_field(req.actor, "authenticated")?, "reviewed_at": req.now,
            "note": req.note, "digest_reviewed": digest,
        });
        let (pending, mut reviewed) = if let Some(existing) = existing {
            if existing["status"] != "pending"
                || existing["provenance"]["origin"]["proposal_id"].as_str() != Some(req.id)
                || existing["digest"].as_str() != Some(digest)
            {
                return Err(ProposalError::Conflict(format!(
                    "{skill}@{version} already exists; choose a new version",
                )));
            }
            if existing["name"].as_str() != Some(skill)
                || existing["version"].as_str() != Some(version)
            {
                return Err(ProposalError::InvalidRecord(
                    "existing release has the wrong identity",
                ));
            }
            (None, existing)
        } else {
            let base_version = key(
                proposal,
                "base_version",
                "proposal base version is absent or invalid",
            )?;
            let changelog = match req.changelog.filter(|value| !value.is_empty()) {
                Some(changelog) => changelog,
                None => key(
                    proposal,
                    "rationale",
                    "proposal rationale is absent or invalid",
                )?,
            };
            let record = json!({
                "name": skill, "version": version, "status": "pending",
                "description": report.description, "digest": digest, "files": package::manifest(&tree),
                "changelog": changelog,
                "provenance": {
                    "store_id": req.store_id, "submitted_by": actor_fields(&proposal["submitted_by"])?,
                    "submitted_at": req.now, "source": source_value(proposal.get("source"))?,
                    "origin": {"type": "proposal", "proposal_id": req.id, "base_version": base_version},
                },
                "validation": validated(&report, req.now, req.validator), "review": null, "withdrawal": null,
            });
            (Some(record.clone()), record)
        };
        reviewed["status"] = json!("reviewed");
        reviewed["review"] = review;
        events.push(event(
            req.actor,
            "version.approved",
            &format!("{skill}@{version}"),
            json!({"digest": digest, "note": req.note, "proposal_id": req.id}),
        ));
        release_version = Some(version);
        Some(Publication {
            tree,
            pending,
            reviewed,
        })
    } else {
        None
    };
    let state = if req.decision == "accept" {
        "accepted"
    } else {
        "rejected"
    };
    let mut updated = proposal.clone();
    updated["status"] = json!(state);
    updated["decision"] = json!({
        "decision": req.decision, "reviewer": reviewer, "decided_at": req.now,
        "note": req.note, "released_version": release_version,
    });
    events.push(event(
        req.actor,
        &format!("proposal.{state}"),
        &format!("{skill}#{}", req.id),
        json!({"note": req.note, "released_version": release_version}),
    ));
    Ok(Decision {
        proposal: updated,
        publication,
        events,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::File;

    fn tree(body: &str) -> Tree {
        [(
            "SKILL.md".into(),
            File {
                executable: false,
                content: format!("---\nname: example\ndescription: Example fixture\n---\n{body}\n")
                    .into_bytes(),
            },
        )]
        .into()
    }
    fn request<'a>(actor: &'a Value, policy: &'a Value, decision: &'a str) -> DecisionRequest<'a> {
        DecisionRequest {
            id: "p0001-abcd",
            decision,
            policy,
            actor,
            note: "checked",
            version: Some("2.0.0"),
            changelog: Some(""),
            now: "2026-01-02T03:04:05Z",
            store_id: "store-abcdefabcdef",
            validator: "skillstore 0.2.0",
        }
    }
    fn creation<'a>(actor: &'a Value, source: Option<&'a Value>) -> CreateRequest<'a> {
        CreateRequest {
            id: "p0001-abcd",
            skill: "example",
            rationale: "\u{001e} Improved explanation. \n",
            actor,
            source,
            now: "2026-01-01T01:02:03Z",
            validator: "skillstore 0.2.0",
        }
    }
    fn base(files: &Tree) -> Value {
        json!({"name":"example","version":"1.1٠.0\n","status":"withdrawn","digest":package::tree_digest(files)})
    }

    #[test]
    fn creation_and_diff_preserve_base_and_required_fields() {
        let actor = json!({"actor":"author","kind":"human","authenticated":true});
        let source = json!({"uri":"https://example.invalid/package"});
        let (old, next) = (tree("Old"), tree("New"));
        let new = propose(
            creation(&actor, Some(&source)),
            &base(&old),
            &package::pack(&next).unwrap(),
        )
        .unwrap();
        assert_eq!(new.proposal["base_version"], "1.1٠.0\n");
        assert_eq!(new.proposal["rationale"], "Improved explanation.");
        assert_eq!(new.proposal["source"], source);
        assert_eq!(new.proposal["status"], "open");
        assert_eq!(new.proposal["submitted_by"], actor);
        assert_eq!(new.proposal["files"], json!(package::manifest(&next)));
        assert_eq!(new.event["action"], "proposal.submitted");
        assert_eq!(new.tree, next);
        assert_eq!(
            proposal_diff(&new.proposal, &old, &next).unwrap()["modified"],
            json!(["SKILL.md"])
        );
        assert!(matches!(
            proposal_diff(&new.proposal, &next, &next),
            Err(ProposalError::Integrity(_))
        ));
        assert!(matches!(
            propose(
                creation(&actor, None),
                &base(&old),
                &package::pack(&old).unwrap()
            ),
            Err(ProposalError::Conflict(_))
        ));
        let mut pending = base(&old);
        pending["status"] = json!("pending");
        assert!(matches!(
            propose(creation(&actor, None), &pending, b"ignored"),
            Err(ProposalError::NotReviewed(_))
        ));
        let mut missing = next;
        missing.remove("SKILL.md");
        let error = propose(
            creation(&actor, None),
            &base(&old),
            &package::pack(&missing).unwrap(),
        )
        .unwrap_err();
        assert_eq!(
            error.rejection_event().unwrap()["action"],
            "proposal.submit_rejected"
        );
    }

    #[test]
    fn decisions_preserve_ordered_events_and_resume_only_exact_pending() {
        let author = json!({"actor":"author","kind":"human","authenticated":false});
        let reviewer = json!({"actor":"reviewer","kind":"human","authenticated":true});
        let policy = json!({"reviewers":["author","reviewer"],"allow_self_review":false,"allow_agent_review":false});
        let old = tree("Old");
        let next = tree("New");
        let proposal = propose(
            creation(&author, None),
            &base(&old),
            &package::pack(&next).unwrap(),
        )
        .unwrap()
        .proposal;
        let decision = decide(request(&reviewer, &policy, "accept"), &proposal, || {
            Ok(AcceptInput {
                tree: next.clone(),
                existing: None,
            })
        })
        .unwrap();
        let publication = decision.publication.unwrap();
        let pending = publication.pending.unwrap();
        assert_eq!(pending["status"], "pending");
        assert_eq!(pending["provenance"]["origin"]["proposal_id"], "p0001-abcd");
        assert_eq!(pending["provenance"]["submitted_by"], author);
        assert_eq!(pending["changelog"], "Improved explanation.");
        assert_eq!(publication.reviewed["status"], "reviewed");
        assert_eq!(publication.reviewed["review"]["reviewer"], "reviewer");
        assert_eq!(decision.proposal["decision"]["released_version"], "2.0.0");
        assert_eq!(
            decision
                .events
                .iter()
                .map(|e| e["action"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["version.approved", "proposal.accepted"]
        );
        let same = decide(request(&reviewer, &policy, "accept"), &proposal, || {
            Ok(AcceptInput {
                tree: next.clone(),
                existing: Some(pending.clone()),
            })
        })
        .unwrap();
        assert!(same.publication.unwrap().pending.is_none());
        assert!(matches!(
            decide(request(&reviewer, &policy, "accept"), &proposal, || Ok(
                AcceptInput {
                    tree: next.clone(),
                    existing: Some(publication.reviewed.clone())
                }
            )),
            Err(ProposalError::Conflict(_))
        ));
        assert!(matches!(
            decide(request(&author, &policy, "accept"), &proposal, || panic!(
                "permission gates loader"
            )),
            Err(ProposalError::Permission(_))
        ));
        let mut invalid = request(&reviewer, &policy, "accept");
        invalid.version = Some("2.0.0\n");
        assert!(matches!(
            decide(invalid, &proposal, || panic!("strict version gates loader")),
            Err(ProposalError::Version(_))
        ));
        let rejection = decide(request(&reviewer, &policy, "reject"), &proposal, || {
            panic!("rejection never reads package")
        })
        .unwrap();
        assert!(rejection.publication.is_none());
        assert_eq!(rejection.events.len(), 1);
        assert_eq!(rejection.events[0]["action"], "proposal.rejected");
        assert!(rejection.proposal["decision"]["released_version"].is_null());
    }
}
