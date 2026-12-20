//! Private SQL half of tracked review. The registry bridge runs while the
//! private BEGIN IMMEDIATE transaction is held, never in the reverse order.
use crate::{
    package,
    tracked_schema::{bundle, owner_id, read_submission, Submission, TrackedReadError},
    tracked_write::{open_writer, transaction, TrackedWriteError},
    validation::{self, Report},
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::{error, fmt, path::Path};

pub struct DecisionRequest<'a> {
    pub id: &'a str,
    pub decision: &'a str,
    pub note: &'a str,
    /// Verified bearer identity; never derived from the request body.
    pub reviewer: &'a str,
    pub reviewer_kind: &'a str,
    pub now: &'a str,
}

pub struct ReviewPolicy {
    /// Return this policy only if the current actor is a designated reviewer.
    pub allow_self_review: bool,
}

#[derive(Debug)]
pub enum DecisionError {
    Usage(&'static str),
    Permission(&'static str),
    Conflict(&'static str),
    Integrity(&'static str),
    Package(String),
    Validation(Report),
    Global(String),
    Read(TrackedReadError),
    Write(TrackedWriteError),
    Sql(rusqlite::Error),
}
impl fmt::Display for DecisionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg)
            | Self::Permission(msg)
            | Self::Conflict(msg)
            | Self::Integrity(msg) => f.write_str(msg),
            Self::Package(msg) | Self::Global(msg) => f.write_str(msg),
            Self::Validation(report) => {
                write!(f, "package failed validation: {}", report.errors.join("; "))
            }
            Self::Read(err) => write!(f, "{err}"),
            Self::Write(err) => write!(f, "{err}"),
            Self::Sql(err) => write!(f, "{err}"),
        }
    }
}
impl error::Error for DecisionError {}
impl From<TrackedReadError> for DecisionError {
    fn from(error: TrackedReadError) -> Self {
        Self::Read(error)
    }
}
impl From<TrackedWriteError> for DecisionError {
    fn from(error: TrackedWriteError) -> Self {
        Self::Write(error)
    }
}
impl From<rusqlite::Error> for DecisionError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}

pub enum Resolution {
    Rejected,
    /// Repeat the idempotent approval audit, but never rewrite the release.
    Existing,
    /// Persist globally, then ensure the idempotent approval audit.
    Publish(Box<Publication>),
}

pub struct Publication {
    pub files: package::Tree,
    pub report: Report,
    pub review: Value,
    pub submitter: Value,
    pub source: Value,
    pub origin: Value,
}

pub struct DecisionContext<'a> {
    db: &'a Connection,
    req: DecisionRequest<'a>,
    row: Submission,
    author: String,
    authorize: &'a mut dyn FnMut() -> Result<ReviewPolicy, DecisionError>,
    reviewed_at: Option<String>,
}

impl DecisionContext<'_> {
    pub fn submission(&self) -> &Submission {
        &self.row
    }
    pub fn note(&self) -> &str {
        self.req.note
    }
    pub fn audit_id(&self) -> String {
        format!("tracked-approval-{}", self.row.id)
    }

    /// Call once, while holding the global registry lock. Pass read/validated
    /// release JSON for this exact name and version; None means confirmed
    /// absent, not a read error. Returning success from the bridge certifies
    /// any requested global publication and audit are durable.
    pub fn resolve(&mut self, existing: Option<&Value>) -> Result<Resolution, DecisionError> {
        if self.reviewed_at.is_some() {
            return Err(DecisionError::Integrity(
                "tracked global review resolved twice",
            ));
        }
        check_policy(
            (self.authorize)()?,
            self.req.reviewer,
            &self.row.submitted_by,
            &self.author,
        )?;
        let approve = self.req.decision == "approve";
        let origin = serde_json::json!({"type":"tracked_submission", "id":self.row.id});
        if let Some(existing) = existing {
            if existing["name"].as_str() != Some(self.row.name.as_str())
                || existing["version"].as_str() != Some(self.row.version.as_str())
            {
                return Err(DecisionError::Integrity(
                    "global release does not match the tracked review",
                ));
            }
            let stored_origin = existing
                .pointer("/provenance/origin")
                .ok_or(DecisionError::Integrity("global release lacks provenance"))?;
            if stored_origin == &origin {
                let review = &existing["review"];
                if !matches!(existing["status"].as_str(), Some("reviewed" | "withdrawn"))
                    || existing["digest"].as_str() != Some(self.row.digest.as_str())
                    || review["digest_reviewed"].as_str() != Some(self.row.digest.as_str())
                {
                    return Err(DecisionError::Integrity(
                        "global release does not match the tracked review",
                    ));
                }
                if !approve
                    || review["reviewer"].as_str() != Some(self.req.reviewer)
                    || review["note"].as_str() != Some(self.req.note)
                {
                    return Err(DecisionError::Conflict(
                        "the exact version was already published; retry the original approval",
                    ));
                }
                let timestamp = review["reviewed_at"]
                    .as_str()
                    .ok_or(DecisionError::Integrity(
                        "global release is missing its review timestamp",
                    ))?;
                self.reviewed_at = Some(timestamp.into());
                return Ok(Resolution::Existing);
            }
            if approve {
                return Err(DecisionError::Conflict(
                    "that global version already exists; submit a new version number",
                ));
            }
        }
        if !approve {
            self.reviewed_at = Some(self.req.now.into());
            return Ok(Resolution::Rejected);
        }
        let bytes = bundle(
            self.db,
            &self.row.owner,
            &self.row.name,
            self.row.revision,
            Some(&self.row.digest),
        )?;
        let (files, order) = package::unpack_ordered(&bytes)
            .map_err(|err| DecisionError::Package(err.to_string()))?;
        let report = validation::validate(
            order.iter().map(|path| (path.as_str(), &files[path])),
            Some(&self.row.name),
        );
        if !report.ok {
            return Err(DecisionError::Validation(report));
        }
        let review = serde_json::json!({
            "decision":"approve", "reviewer":self.req.reviewer, "reviewer_kind":self.req.reviewer_kind,
            "authenticated":true, "reviewed_at":self.req.now, "note":self.req.note, "digest_reviewed":self.row.digest
        });
        let submitter = serde_json::json!({"actor":self.row.submitted_by, "kind":self.row.submitted_kind, "authenticated":true});
        self.reviewed_at = Some(self.req.now.into());
        Ok(Resolution::Publish(Box::new(Publication {
            files,
            report,
            review,
            submitter,
            origin,
            source: serde_json::json!({"type":"tracked_submission"}),
        })))
    }
}

fn check_policy(
    policy: ReviewPolicy,
    reviewer: &str,
    submitter: &str,
    author: &str,
) -> Result<(), DecisionError> {
    if !policy.allow_self_review && (reviewer == submitter || reviewer == author) {
        return Err(DecisionError::Permission(
            "reviewer submitted or saved this content and cannot also review it",
        ));
    }
    Ok(())
}

fn submission(db: &Connection, id: &str) -> Result<Submission, DecisionError> {
    let mut stmt = db.prepare(r#"SELECT "id","owner","name","revision","version","digest","submitted_by","submitted_kind","submitted_at","status","reviewer","decided_at","note" FROM "submissions" WHERE "id"=?1"#)?;
    let mut rows = stmt.query(params![id])?;
    Ok(read_submission(rows.next()?.ok_or(
        TrackedReadError::NotFound("no matching review submission"),
    )?)?)
}

pub fn decide(
    root: impl AsRef<Path>,
    req: DecisionRequest<'_>,
    mut authorize: impl FnMut() -> Result<ReviewPolicy, DecisionError>,
    with_global: impl FnOnce(&mut DecisionContext<'_>) -> Result<(), DecisionError>,
) -> Result<Submission, DecisionError> {
    if req.reviewer_kind != "human" {
        return Err(DecisionError::Permission(
            "a designated human reviewer is required",
        ));
    }
    owner_id(req.reviewer)?;
    authorize()?;
    let status = match req.decision {
        "approve" if req.note.chars().take(4001).count() <= 4000 => "reviewed",
        "reject" if req.note.chars().take(4001).count() <= 4000 => "rejected",
        _ => {
            return Err(DecisionError::Usage(
                "choose approve or reject and provide a note of at most 4000 characters",
            ))
        }
    };
    if req.id.len() != 32
        || !req
            .id
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(DecisionError::Usage("invalid review ID"));
    }
    let mut db = open_writer(root.as_ref())?;
    let tx = transaction(&mut db)?;
    let row = submission(&tx, req.id)?;
    let author: String = tx.query_row(
        r#"SELECT "saved_by" FROM "revisions" WHERE "owner"=?1 AND "name"=?2 AND "revision"=?3"#,
        params![row.owner, row.name, row.revision], |r| r.get(0),
    ).optional()?.ok_or(DecisionError::Integrity("tracked review is missing its private revision"))?;
    check_policy(authorize()?, req.reviewer, &row.submitted_by, &author)?;
    if row.status != "pending" {
        if row.status == status
            && row.reviewer.as_deref() == Some(req.reviewer)
            && row.note.as_deref() == Some(req.note)
        {
            tx.commit()?;
            return Ok(row);
        }
        return Err(DecisionError::Conflict(
            "this submission already has a decision",
        ));
    }
    let mut ctx = DecisionContext {
        db: &tx,
        req,
        row,
        author,
        authorize: &mut authorize,
        reviewed_at: None,
    };
    with_global(&mut ctx)?;
    let timestamp = ctx.reviewed_at.ok_or(DecisionError::Integrity(
        "global bridge did not resolve tracked review",
    ))?;
    let size = tx.execute(
        r#"UPDATE "submissions" SET "status"=?1,"reviewer"=?2,"decided_at"=?3,"note"=?4 WHERE "id"=?5 AND "status"='pending'"#,
        params![status, ctx.req.reviewer, timestamp, ctx.req.note, ctx.req.id],
    )?;
    if size != 1 {
        return Err(DecisionError::Integrity(
            "pending tracked review disappeared",
        ));
    }
    let row = submission(&tx, ctx.req.id)?;
    tx.commit()?;
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "012345678901234567890123456789ab";
    fn fixture(dir: &Path) {
        let mut db = open_writer(dir).unwrap();
        let tx = transaction(&mut db).unwrap();
        tx.execute_batch("
            INSERT INTO revisions VALUES ('agent','sample',1,'sha256:fake','sample','author','yesterday',X'00');
            INSERT INTO submissions (id,owner,name,revision,version,digest,submitted_by,submitted_kind,submitted_at,status)
            VALUES ('012345678901234567890123456789ab','agent','sample',1,'1.0.0','sha256:fake','submitter','human','today','pending');
        ").unwrap();
        tx.commit().unwrap();
    }
    fn req<'a>(who: &'a str, decision: &'a str, note: &'a str) -> DecisionRequest<'a> {
        DecisionRequest {
            id: ID,
            decision,
            note,
            reviewer: who,
            reviewer_kind: "human",
            now: "later",
        }
    }
    fn authorized() -> Result<ReviewPolicy, DecisionError> {
        Ok(ReviewPolicy {
            allow_self_review: false,
        })
    }
    fn origin_release() -> Value {
        serde_json::json!({
            "name":"sample","version":"1.0.0","status":"withdrawn","digest":"sha256:fake",
            "provenance":{"origin":{"type":"tracked_submission","id":ID}},
            "review":{"digest_reviewed":"sha256:fake","reviewer":"reviewer","note":"ok","reviewed_at":"earlier"}
        })
    }

    #[test]
    fn self_review_checks_both_private_identities_and_revocation_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        fixture(dir.path());
        for who in ["author", "submitter"] {
            assert!(matches!(
                decide(
                    dir.path(),
                    req(who, "reject", "no"),
                    authorized,
                    |_| panic!("global lock must not be taken")
                ),
                Err(DecisionError::Permission(_))
            ));
        }
        let mut checks = 0;
        let error = decide(
            dir.path(),
            req("reviewer", "reject", "no"),
            || {
                checks += 1;
                if checks == 3 {
                    return Err(DecisionError::Permission("revoked"));
                }
                authorized()
            },
            |ctx| {
                ctx.resolve(None)?;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(matches!(error, DecisionError::Permission("revoked")));
        let result = decide(
            dir.path(),
            req("reviewer", "reject", "no"),
            authorized,
            |ctx| {
                assert!(matches!(ctx.resolve(None)?, Resolution::Rejected));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(result.status, "rejected");
        assert_eq!(result.decided_at.as_deref(), Some("later"));
    }

    #[test]
    fn reconciles_exact_ticket_after_global_audit_error_without_reading_private_bundle() {
        let dir = tempfile::tempdir().unwrap();
        fixture(dir.path());
        let release = origin_release();
        assert!(matches!(
            decide(
                dir.path(),
                req("reviewer", "approve", "ok"),
                authorized,
                |ctx| {
                    assert!(matches!(ctx.resolve(Some(&release))?, Resolution::Existing));
                    Err(DecisionError::Global("audit failed".into()))
                }
            ),
            Err(DecisionError::Global(_))
        ));
        assert!(matches!(
            decide(
                dir.path(),
                req("reviewer", "reject", "ok"),
                authorized,
                |ctx| {
                    ctx.resolve(Some(&release))?;
                    Ok(())
                }
            ),
            Err(DecisionError::Conflict(_))
        ));
        let result = decide(
            dir.path(),
            req("reviewer", "approve", "ok"),
            authorized,
            |ctx| {
                assert!(matches!(ctx.resolve(Some(&release))?, Resolution::Existing));
                assert_eq!(ctx.audit_id(), format!("tracked-approval-{ID}"));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(result.decided_at.as_deref(), Some("earlier"));
        assert_eq!(
            decide(
                dir.path(),
                req("reviewer", "approve", "ok"),
                authorized,
                |_| panic!("exact SQL retry must not take global lock")
            )
            .unwrap(),
            result
        );
        assert!(matches!(
            decide(
                dir.path(),
                req("reviewer", "approve", "changed"),
                authorized,
                |_| panic!("no global lock")
            ),
            Err(DecisionError::Conflict(_))
        ));
    }
}
