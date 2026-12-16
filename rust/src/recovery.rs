//! Opt-in recovery for the candidate executable. Inspect only known
//! Python-compatible journals, then let their typed handlers reacquire the
//! registry lock and revalidate the exact on-disk transaction before writing.

use crate::{
    audit_log::strict_json,
    metadata_journal::MetadataJournal,
    proposal_store,
    registry::{Registry, RegistryError},
    submission::{self, PrepareError},
    submit_intent::SubmissionIntent,
};
use rustix::fs;
use serde_json::Value;
use std::path::Path;

#[derive(Debug)]
pub enum ReopenError {
    Registry(RegistryError),
    Recovery(PrepareError),
}
impl std::fmt::Display for ReopenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Registry(error) => std::fmt::Display::fmt(error, f),
            Self::Recovery(error) => std::fmt::Display::fmt(error, f),
        }
    }
}
impl std::error::Error for ReopenError {}

pub fn open(path: &Path) -> Result<Registry, ReopenError> {
    match Registry::open(path) {
        Ok(registry) => return Ok(registry),
        Err(RegistryError::PendingTransaction) => {}
        Err(error) => return Err(ReopenError::Registry(error)),
    }
    recover_known(path).map_err(ReopenError::Recovery)?;
    Registry::open(path).map_err(ReopenError::Registry)
}

pub fn recover_known(path: &Path) -> Result<(), PrepareError> {
    const MAX_JOURNAL: usize = 12 * 1024 * 1024;
    let root = fs::open(path, submission::directory_flags(), fs::Mode::empty())
        .map_err(submission::phase("open registry for recovery inspection"))?;
    let fd = match submission::private_regular(&root, ".transaction.json") {
        Ok(fd) => fd,
        Err(PrepareError::Io(_, error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(())
        }
        Err(other) => return Err(other),
    };
    let raw = submission::read_bounded(fd, MAX_JOURNAL)?;
    if SubmissionIntent::decode(&raw).is_ok() {
        submission::recover(path)?;
    } else if MetadataJournal::decode(&raw).is_ok() {
        submission::recover_decision(path)?;
    } else {
        let raw = strict_json(&raw).map_err(PrepareError::Json)?;
        let first = raw
            .get("records")
            .and_then(Value::as_array)
            .and_then(|rows| rows.first());
        if first
            .and_then(|row| row.get("path"))
            .and_then(Value::as_str)
            .is_some_and(|path| {
                matches!(
                    path.split('/').collect::<Vec<_>>().as_slice(),
                    ["proposals", _, "proposal.json"]
                )
            })
        {
            proposal_store::recover(path)?;
        } else {
            return Err(PrepareError::Refused(
                "unrecognized registry journal; inspect it before retrying",
            ));
        }
    }
    Ok(())
}
