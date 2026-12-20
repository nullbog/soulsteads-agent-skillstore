//! Read-only Skillstore RPC dispatch shared by native transports. Authentication,
//! protocol admission, and the private library are separate scopes.

use crate::registry::{Registry, RegistryError};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Map, Value};

#[derive(Debug)]
pub struct RpcError {
    pub status: u16,
    pub body: Value,
}
impl RpcError {
    fn new(status: u16, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            body: json!({"ok": false, "error": code, "message": message.into()}),
        }
    }
    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(400, "usage_error", message)
    }
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(403, "permission_denied", message)
    }
    pub fn internal() -> Self {
        Self::new(500, "error", "internal server error")
    }
}
impl From<RegistryError> for RpcError {
    fn from(err: RegistryError) -> Self {
        match err {
            RegistryError::InvalidName | RegistryError::InvalidVersion => {
                Self::usage(err.to_string())
            }
            RegistryError::NotFound(_) | RegistryError::LookupNotFound(_) => {
                Self::new(404, "not_found", err.to_string())
            }
            RegistryError::Busy | RegistryError::PendingTransaction => {
                Self::new(409, "conflict", err.to_string())
            }
            RegistryError::NoReviewedRelease => Self::new(409, "not_reviewed", err.to_string()),
            RegistryError::InstructionsNotReviewed => {
                Self::new(409, "not_reviewed", err.to_string())
            }
            RegistryError::InstructionsDigestMismatch => {
                Self::new(409, "conflict", err.to_string())
            }
            RegistryError::InstructionsIntegrity => {
                Self::new(500, "integrity_error", err.to_string())
            }
            RegistryError::Package(_) => Self::new(500, "integrity_error", err.to_string()),
            _ => Self::internal(),
        }
    }
}
type Params = Map<String, Value>;
type Result<T> = std::result::Result<T, RpcError>;
fn optional<'a>(params: &'a Params, key: &'static str) -> Result<Option<&'a str>> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        _ => Err(RpcError::usage(format!("bad parameter: {key}"))),
    }
}
fn string<'a>(params: &'a Params, key: &'static str) -> Result<&'a str> {
    optional(params, key)?.ok_or_else(|| RpcError::usage(format!("missing parameter: {key}")))
}
fn instructions_digest(params: &Params) -> Result<&str> {
    params
        .get("digest")
        .and_then(Value::as_str)
        .filter(|value| crate::package::canonical_digest(value))
        .ok_or_else(|| RpcError::usage("invalid instructions digest"))
}
fn known(method: &str, params: &Params, allowed: &[&str]) -> Result<()> {
    let mut unknown = params
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .collect::<Vec<_>>();
    unknown.sort();
    if !unknown.is_empty() {
        return Err(RpcError::usage(format!(
            "unknown parameters for {method}: {unknown:?}"
        )));
    }
    Ok(())
}

pub fn read(
    store: &Registry,
    location: &str,
    version: &str,
    method: &str,
    params: &Params,
) -> Result<Value> {
    match method {
        "info" => {
            known(method, params, &[])?;
            Ok(store.info(location, version)?)
        }
        "list_skills" => {
            known(method, params, &["query", "include_unreviewed"])?;
            let include = match params.get("include_unreviewed") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(value)) => *value,
                _ => return Err(RpcError::usage("bad parameter: include_unreviewed")),
            };
            Ok(json!(
                store.list_skills(optional(params, "query")?, include)?
            ))
        }
        "skill_info" => {
            known(method, params, &["name"])?;
            Ok(store.skill_info(string(params, "name")?)?)
        }
        "release" => {
            known(method, params, &["name", "version"])?;
            let name = string(params, "name")?;
            if let Some(version) = optional(params, "version")? {
                Ok(store.release(name, version)?)
            } else {
                Ok(store.latest_reviewed(name)?)
            }
        }
        "package" => {
            known(method, params, &["name", "version"])?;
            let package = store.package(string(params, "name")?, string(params, "version")?)?;
            Ok(json!({"package_b64": STANDARD.encode(package)}))
        }
        "skill_instructions" => {
            known(method, params, &["name", "version", "digest"])?;
            let digest = instructions_digest(params)?;
            let version = params
                .get("version")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::usage("an exact release version is required"))?;
            let name = string(params, "name")?;
            let text = store.instructions(name, version, digest)?;
            Ok(json!({"name": name, "version": version, "digest": digest, "text": text}))
        }
        "diff" => {
            known(method, params, &["name", "from_version", "to_version"])?;
            let name = string(params, "name")?;
            let from = string(params, "from_version")?;
            let to = string(params, "to_version")?;
            let mut value = json!(store.diff(name, from, to)?);
            value["name"] = json!(name);
            value["from"] = json!(from);
            value["to"] = json!(to);
            Ok(value)
        }
        "list_proposals" => {
            known(method, params, &["skill", "status"])?;
            let mut proposals = store.proposals(optional(params, "skill")?)?;
            if let Some(status) = optional(params, "status")?.filter(|s| !s.is_empty()) {
                proposals.retain(|proposal| proposal["status"] == status);
            }
            Ok(json!(proposals))
        }
        "proposal" | "proposal_diff" => {
            known(method, params, &["proposal_id"])?;
            let id = string(params, "proposal_id")?;
            if method == "proposal" {
                Ok(store.proposal(id)?)
            } else {
                Ok(store.proposal_diff(id)?)
            }
        }
        "verify" => {
            known(method, params, &[])?;
            Ok(store.verify()?)
        }
        "audit" => {
            known(method, params, &["limit", "subject"])?;
            let limit = match params.get("limit") {
                None | Some(Value::Null) => 50,
                Some(value) => value
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| RpcError::usage("bad parameter: limit"))?,
            };
            let subject = optional(params, "subject")?.filter(|s| !s.is_empty());
            let Some(subject) = subject else {
                return Ok(json!(store.audit(limit)?));
            };
            let prefix = format!("{subject}@");
            let mut events = store.audit(0)?;
            events.retain(|e| {
                e["subject"]
                    .as_str()
                    .is_some_and(|s| s == subject || s.starts_with(&prefix))
            });
            if limit != 0 {
                events = events.split_off(events.len().saturating_sub(limit));
            }
            Ok(json!(events))
        }
        _ => Err(RpcError::usage(format!(
            "unknown or unsupported method '{method}'"
        ))),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl From<crate::submission::PrepareError> for RpcError {
    fn from(err: crate::submission::PrepareError) -> Self {
        use crate::{review_policy::ReviewError as R, submission::PrepareError as P};
        let text = err.to_string();
        match err {
            P::BadPackage(_) => Self::new(422, "validation_failed", text),
            P::NotFound(_) => Self::new(404, "not_found", text),
            P::Proposal(cause) => {
                use crate::proposal_policy::ProposalError as P2;
                match *cause {
                    P2::Permission(_) => Self::forbidden(text),
                    P2::Conflict(_) => Self::new(409, "conflict", text),
                    P2::Integrity(_) => Self::new(500, "integrity_error", text),
                    P2::NotReviewed(_) => Self::new(409, "not_reviewed", text),
                    P2::Package { .. } => Self::new(422, "validation_failed", text),
                    P2::Validation { report, .. } => {
                        let mut error = Self::new(422, "validation_failed", text);
                        error.body["report"] = json!(report);
                        error
                    }
                    _ => Self::usage(text),
                }
            }

            P::InvalidPackage(report) => {
                let mut error = Self::new(422, "validation_failed", text);
                error.body["report"] = json!(report);
                error
            }
            P::Review(cause) => match *cause {
                R::Usage(_) => Self::usage(text),
                R::Permission(_) => Self::forbidden(text),
                R::Conflict(_) => Self::new(409, "conflict", text),
                R::Integrity(_) => Self::new(500, "integrity_error", text),
                R::Validation(report) => {
                    let mut error = Self::new(422, "validation_failed", text);
                    error.body["report"] = json!(report);
                    error
                }
                _ => Self::internal(),
            },
            P::Refused(reason)
                if reason.starts_with("invalid") || reason.ends_with("admission limits") =>
            {
                Self::usage(text)
            }
            P::Refused(_) => Self::new(409, "conflict", text),
            _ => Self::internal(),
        }
    }
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
impl From<crate::tracked_schema::TrackedReadError> for RpcError {
    fn from(err: crate::tracked_schema::TrackedReadError) -> Self {
        use crate::tracked_schema::TrackedReadError as T;
        match err {
            T::Usage(message) => Self::usage(message),
            T::NotFound(message) => Self::new(404, "not_found", message),
            T::NeedsRecovery => Self::new(409, "conflict", err.to_string()),
            T::UnsafeStorage | T::Schema | T::InvalidRow | T::Integrity(_) => {
                Self::new(500, "integrity_error", err.to_string())
            }
            _ => Self::internal(),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn owner_id(value: &str) -> Result<&str> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:@-".contains(&b))
    {
        return Err(RpcError::usage(
            "agent/actor ID must be 1–128 letters, digits, or ._:@-",
        ));
    }
    Ok(value)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn native_http(
    root: &std::path::Path,
    location: &str,
    version: &str,
    private: bool,
    request: crate::http_transport::RpcRequest,
) -> Result<Value> {
    let actor = crate::access_tokens::authenticate(root, request.authorization.as_deref())
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::PermissionDenied {
                RpcError::forbidden(err.to_string())
            } else {
                RpcError::internal()
            }
        })?;
    if private && actor.is_none() {
        return Err(RpcError::forbidden("this store requires an access token"));
    }
    let method = request.method.as_str();
    let params = &request.params;
    if method.starts_with("tracked_") {
        let actor = actor
            .as_ref()
            .ok_or_else(|| RpcError::forbidden("agent library requires a bearer token"))?;
        return tracked(root, location, version, actor, method, params);
    }
    match method {
        "propose" | "decide_proposal" => {
            let actor = actor
                .as_ref()
                .ok_or_else(|| RpcError::forbidden(format!("{method} requires an access token")))?;
            let actor = json!({"actor": actor.actor, "kind": actor.kind, "authenticated": true});
            if method == "propose" {
                known(
                    method,
                    params,
                    &[
                        "package_b64",
                        "skill",
                        "rationale",
                        "base_version",
                        "source",
                    ],
                )?;
                let skill = string(params, "skill")?;
                let blob = STANDARD
                    .decode(string(params, "package_b64")?)
                    .map_err(|_| RpcError::usage("package_b64 is not valid base64"))?;
                let latest;
                let base = match optional(params, "base_version")? {
                    Some(version) => version,
                    None => {
                        latest = Registry::open(root)?.latest_reviewed(skill)?;
                        latest["version"].as_str().ok_or_else(RpcError::internal)?
                    }
                };
                Ok(crate::proposal_store::propose(
                    root,
                    skill,
                    base,
                    &actor,
                    string(params, "rationale")?,
                    &blob,
                    params.get("source"),
                )?)
            } else {
                known(
                    method,
                    params,
                    &["proposal_id", "decision", "note", "version", "changelog"],
                )?;
                Ok(crate::proposal_store::decide(
                    root,
                    string(params, "proposal_id")?,
                    string(params, "decision")?,
                    optional(params, "version")?,
                    &actor,
                    optional(params, "note")?.unwrap_or(""),
                    optional(params, "changelog")?,
                )?)
            }
        }
        "submit" | "review" | "withdraw" => {
            let actor = actor
                .as_ref()
                .ok_or_else(|| RpcError::forbidden(format!("{method} requires an access token")))?;
            if method == "submit" {
                known(
                    method,
                    params,
                    &["package_b64", "version", "source", "changelog"],
                )?;
                let archive = STANDARD
                    .decode(string(params, "package_b64")?)
                    .map_err(|_| RpcError::usage("package_b64 is not valid base64"))?;
                let src = params
                    .get("source")
                    .filter(|v| !v.is_null())
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "unspecified"}));
                let src = if src.as_object().is_some_and(Map::is_empty) {
                    json!({"type": "unspecified"})
                } else {
                    src
                };
                Ok(crate::submission::submit_http(
                    root,
                    &archive,
                    string(params, "version")?,
                    actor,
                    src,
                    optional(params, "changelog")?.unwrap_or(""),
                )?)
            } else {
                let (choice, note) = if method == "review" {
                    known(method, params, &["name", "version", "decision", "note"])?;
                    let decision = string(params, "decision")?;
                    if !matches!(decision, "approve" | "reject") {
                        return Err(RpcError::usage("decision must be 'approve' or 'reject'"));
                    }
                    (decision, optional(params, "note")?.unwrap_or(""))
                } else {
                    known(method, params, &["name", "version", "reason"])?;
                    ("withdraw", string(params, "reason")?)
                };
                Ok(crate::submission::decide_http(
                    root,
                    string(params, "name")?,
                    string(params, "version")?,
                    actor,
                    choice,
                    note,
                )?)
            }
        }
        _ => read(&Registry::open(root)?, location, version, method, params),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn tracked(
    root: &std::path::Path,
    location: &str,
    version: &str,
    actor: &crate::access_tokens::Actor,
    method: &str,
    params: &Params,
) -> Result<Value> {
    use crate::tracked_schema::TrackedLibrary;
    let operator = actor.kind == "human" && actor.tracked_operator;
    let can_review = || -> Result<bool> {
        if actor.kind != "human" {
            return Ok(false);
        }
        let info = Registry::open(root)?.info(location, version)?;
        Ok(info["policy"]["reviewers"]
            .as_array()
            .is_some_and(|accounts| accounts.iter().any(|account| *account == actor.actor)))
    };
    let owner = || -> Result<&str> {
        let supplied = optional(params, "owner")?;
        if operator {
            if let Some(owner) = supplied {
                return owner_id(owner);
            }
        }
        if actor.kind == "agent" && supplied.is_none_or(|owner| owner == actor.actor) {
            return owner_id(&actor.actor);
        }
        Err(RpcError::forbidden(
            "agent library access denied; operators must select an agent",
        ))
    };
    let revision = |key| -> Result<i64> {
        params
            .get(key)
            .and_then(Value::as_i64)
            .filter(|n| *n > 0 && *n < i64::MAX)
            .ok_or_else(|| RpcError::usage("invalid revision number"))
    };
    match method {
        "tracked_access" => {
            known(method, params, &[])?;
            Ok(json!({"own": actor.kind == "agent", "operate": operator, "review": can_review()?}))
        }
        "tracked_save" => {
            use crate::tracked_write::{self, SaveRequest};
            known(
                method,
                params,
                &["owner", "package_b64", "expected_revision"],
            )?;
            let owner = owner()?;
            let expected = params
                .get("expected_revision")
                .and_then(Value::as_i64)
                .filter(|n| *n >= 0 && *n < i64::MAX)
                .ok_or_else(|| RpcError::usage("invalid revision number"))?;
            let archive = STANDARD
                .decode(string(params, "package_b64")?)
                .map_err(|_| RpcError::usage("package_b64 is not valid base64"))?;
            Ok(json!(tracked_write::save(
                root,
                SaveRequest {
                    owner,
                    actor: &actor.actor,
                    expected_revision: expected,
                    archive: &archive,
                    now: &crate::submission::timestamp(),
                }
            )?))
        }
        "tracked_submit" => {
            use crate::tracked_write::{self, SubmitRequest};
            known(
                method,
                params,
                &["owner", "name", "revision", "version", "guard_version"],
            )?;
            let owner = owner()?;
            let guard_version = match params.get("guard_version") {
                None => false,
                Some(Value::Bool(value)) => *value,
                _ => return Err(RpcError::usage("guard_version must be a boolean")),
            };
            Ok(json!(tracked_write::submit(
                root,
                SubmitRequest {
                    owner,
                    actor: &actor.actor,
                    actor_kind: &actor.kind,
                    name: string(params, "name")?,
                    revision: revision("revision")?,
                    version: string(params, "version")?,
                    guard_version,
                    now: &crate::submission::timestamp(),
                }
            )?))
        }
        "tracked_owners" => {
            known(method, params, &["after_owner"])?;
            if !operator {
                return Err(RpcError::forbidden(
                    "only the designated operator can list agent libraries",
                ));
            }
            Ok(json!(
                TrackedLibrary::open(root)?.owners(optional(params, "after_owner")?)?
            ))
        }
        "tracked_list" => {
            known(method, params, &["owner", "after_name"])?;
            let owner = owner()?;
            Ok(json!(
                TrackedLibrary::open(root)?.list(owner, optional(params, "after_name")?)?
            ))
        }
        "tracked_history" => {
            known(method, params, &["owner", "name", "before_revision"])?;
            let owner = owner()?;
            let before = if params.get("before_revision").is_none_or(Value::is_null) {
                None
            } else {
                Some(revision("before_revision")?)
            };
            Ok(json!(TrackedLibrary::open(root)?.history(
                owner,
                string(params, "name")?,
                before
            )?))
        }
        "tracked_package" => {
            known(method, params, &["owner", "name", "revision"])?;
            let owner = owner()?;
            let bytes = TrackedLibrary::open(root)?.package(
                owner,
                string(params, "name")?,
                revision("revision")?,
            )?;
            Ok(json!({"package_b64": STANDARD.encode(bytes)}))
        }
        "tracked_decide" => {
            known(method, params, &["id", "decision", "note"])?;
            if !can_review()? {
                return Err(RpcError::forbidden(
                    "a designated human reviewer is required",
                ));
            }
            Ok(json!(crate::tracked_publication::decide(
                root,
                actor,
                string(params, "id")?,
                string(params, "decision")?,
                optional(params, "note")?.unwrap_or("")
            )?))
        }
        "tracked_reviews" => {
            known(method, params, &["after_id"])?;
            if !can_review()? {
                return Err(RpcError::forbidden(
                    "a designated human reviewer is required",
                ));
            }
            Ok(json!(
                TrackedLibrary::open(root)?.reviews(optional(params, "after_id")?)?
            ))
        }
        "tracked_review_instructions" => {
            if !can_review()? {
                return Err(RpcError::forbidden(
                    "a designated human reviewer is required",
                ));
            }
            known(method, params, &["id", "digest"])?;
            let digest = instructions_digest(params)?;
            let id = string(params, "id")?;
            let library = TrackedLibrary::open(root)?;
            let submission = library.submission(id)?;
            if submission.digest != digest {
                return Err(RpcError::new(
                    409,
                    "conflict",
                    "the selected submission digest differs",
                ));
            }
            let files = library.submitted_tree(&submission)?;
            let text = files
                .get("SKILL.md")
                .and_then(|file| std::str::from_utf8(&file.content).ok())
                .ok_or_else(|| {
                    RpcError::new(
                        500,
                        "integrity_error",
                        "submitted instructions failed verification",
                    )
                })?;
            Ok(
                json!({"id": id, "name": submission.name, "version": submission.version,
                        "revision": submission.revision, "digest": digest, "text": text}),
            )
        }
        "tracked_review_package" | "tracked_review_context" => {
            known(method, params, &["id"])?;
            if !can_review()? {
                return Err(RpcError::forbidden(
                    "a designated human reviewer is required",
                ));
            }
            let id = string(params, "id")?;
            let library = TrackedLibrary::open(root)?;
            let (_digest, bytes) = library.review_package(id)?;
            if method == "tracked_review_package" {
                return Ok(json!({"package_b64": STANDARD.encode(bytes)}));
            }
            let submission = library.submission(id)?;
            let files = crate::package::unpack(&bytes).map_err(|_| RpcError::internal())?;
            let validation = crate::validation::validate(
                files.iter().map(|(name, file)| (name.as_str(), file)),
                Some(&submission.name),
            );
            if !validation.ok {
                return Err(RpcError::internal());
            }
            let registry = Registry::open(root)?;
            let comparison = match registry.latest_reviewed(&submission.name) {
                Ok(latest) => {
                    let version = latest["version"].as_str().ok_or_else(RpcError::internal)?;
                    let archived = registry.package(&submission.name, version)?;
                    let old =
                        crate::package::unpack(&archived).map_err(|_| RpcError::internal())?;
                    json!({"base": {"version": version, "digest":latest["digest"]},
                        "diff": crate::diff::diff_trees(&old, &files, &format!("{}@{version}", submission.name), &format!("tracked-{id}"))})
                }
                Err(
                    RegistryError::NotFound(_)
                    | RegistryError::LookupNotFound(_)
                    | RegistryError::NoReviewedRelease,
                ) => Value::Null,
                Err(err) => return Err(err.into()),
            };
            Ok(
                json!({"submission": submission, "package": {"digest": submission.digest,
                        "manifest": crate::package::manifest(&files), "validation": validation}, "comparison": comparison}),
            )
        }
        _ => Err(RpcError::usage(format!(
            "unknown or unsupported method '{method}'"
        ))),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl From<crate::tracked_write::TrackedWriteError> for RpcError {
    fn from(error: crate::tracked_write::TrackedWriteError) -> Self {
        use crate::tracked_write::TrackedWriteError as E;
        let message = error.to_string();
        match error {
            E::Usage(_) | E::Version(_) => Self::usage(message),
            E::Conflict { current_revision } => {
                let mut result = Self::new(409, "conflict", message);
                result.body["current_revision"] = json!(current_revision);
                result
            }
            E::ReviewVersionConflict => {
                let mut result = Self::new(409, "conflict", message);
                result.body["reason"] = json!("review-version-conflict");
                result
            }
            E::Validation(report) => {
                let mut result = Self::new(422, "validation_failed", message);
                result.body["report"] = json!(report);
                result
            }
            E::Package(_) => Self::new(422, "validation_failed", message),
            E::UnsafeStorage => Self::new(500, "integrity_error", message),
            E::NeedsRecovery => Self::new(409, "conflict", message),
            E::Read(read) => read.into(),
            _ => Self::internal(),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl From<crate::tracked_decision::DecisionError> for RpcError {
    fn from(err: crate::tracked_decision::DecisionError) -> Self {
        use crate::tracked_decision::DecisionError as D;
        match err {
            D::Usage(msg) => Self::usage(msg),
            D::Permission(msg) => Self::forbidden(msg),
            D::Conflict(msg) => Self::new(409, "conflict", msg),
            D::Integrity(msg) => Self::new(500, "integrity_error", msg),
            D::Validation(report) => {
                let mut error = Self::new(
                    422,
                    "validation_failed",
                    format!("package failed validation: {}", report.errors.join("; ")),
                );
                error.body["report"] = json!(report);
                error
            }
            D::Read(err) => err.into(),
            D::Write(err) => err.into(),
            _ => Self::internal(),
        }
    }
}
