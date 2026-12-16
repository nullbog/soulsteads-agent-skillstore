//! Typed codec for Python's closed v1 submit-intent envelope.
//! This verifies syntax and bound metadata bytes; filesystem identity, stage
//! inventory, audit ordering, and crash recovery are separate qualifications.

use crate::version::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{error::Error, fmt};

pub const MAX_JOURNAL_BYTES: usize = 4096;
const KIND: &str = "skillstore.submit-intent";
const VERSION: u64 = 1;

// Field declaration order matches Python json.dumps(..., sort_keys=True).
// Strings in the v1 canonical ASCII subset need no JSON Unicode escaping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmissionIntent {
    event_id: String,
    journal_version: u64,
    kind: String,
    metadata_bytes: u64,
    metadata_sha256: String,
    name: String,
    release_version: String,
    stage: String,
    stage_identity: [u64; 2],
}

#[derive(Debug)]
pub enum IntentError {
    Oversize,
    Json(serde_json::Error),
    WrongKind,
    WrongVersion,
    InvalidName,
    InvalidReleaseVersion,
    InvalidEventId,
    InvalidStage,
    InvalidStageIdentity,
    InvalidMetadataDigest,
    InvalidMetadataSize,
    MetadataMismatch,
}

impl fmt::Display for IntentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Oversize => f.write_str("submission intent exceeds its maximum size"),
            Self::Json(error) => write!(f, "malformed submission intent: {error}"),
            Self::WrongKind => f.write_str("malformed submission journal envelope"),
            Self::WrongVersion => f.write_str("unsupported submission journal version"),
            Self::InvalidName => f.write_str("submission journal has an invalid skill name"),
            Self::InvalidReleaseVersion => f.write_str("submission journal has an invalid version"),
            Self::InvalidEventId => f.write_str("submission journal has an invalid event id"),
            Self::InvalidStage => {
                f.write_str("submission journal stage does not match its event id")
            }
            Self::InvalidStageIdentity => {
                f.write_str("submission journal has an invalid directory identity")
            }
            Self::InvalidMetadataDigest => {
                f.write_str("submission journal has an invalid metadata digest")
            }
            Self::InvalidMetadataSize => {
                f.write_str("submission journal has an invalid metadata size")
            }
            Self::MetadataMismatch => {
                f.write_str("submission metadata does not match its recorded size and digest")
            }
        }
    }
}

impl Error for IntentError {}

fn hex_lower(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

impl SubmissionIntent {
    /// Build an envelope over exact staged release metadata and (dev, ino).
    /// This function does not create or durably stage anything.
    pub fn new(
        name: &str,
        version: &str,
        event_id: &str,
        stage_identity: [u64; 2],
        metadata: &[u8],
    ) -> Result<Self, IntentError> {
        let intent = Self {
            event_id: event_id.into(),
            journal_version: VERSION,
            kind: KIND.into(),
            metadata_bytes: metadata.len() as u64,
            metadata_sha256: hash(metadata),
            name: name.into(),
            release_version: version.into(),
            stage: format!(".submit-{event_id}"),
            stage_identity,
        };
        intent.validate()?;
        Ok(intent)
    }

    pub fn decode(raw: &[u8]) -> Result<Self, IntentError> {
        if raw.len() > MAX_JOURNAL_BYTES {
            return Err(IntentError::Oversize);
        }
        let intent: Self = serde_json::from_slice(raw).map_err(IntentError::Json)?;
        intent.validate()?;
        Ok(intent)
    }

    pub fn encode(&self) -> Result<Vec<u8>, IntentError> {
        self.validate()?;
        let mut raw = serde_json::to_vec_pretty(self).map_err(IntentError::Json)?;
        raw.push(b'\n');
        if raw.len() > MAX_JOURNAL_BYTES {
            return Err(IntentError::Oversize);
        }
        Ok(raw)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn version(&self) -> &str {
        &self.release_version
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn event_id(&self) -> &str {
        &self.event_id
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn stage(&self) -> &str {
        &self.stage
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn identity(&self) -> [u64; 2] {
        self.stage_identity
    }

    pub fn verify_metadata(&self, metadata: &[u8]) -> Result<(), IntentError> {
        if metadata.len() as u64 != self.metadata_bytes || hash(metadata) != self.metadata_sha256 {
            return Err(IntentError::MetadataMismatch);
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), IntentError> {
        if self.kind != KIND {
            return Err(IntentError::WrongKind);
        }
        if self.journal_version != VERSION {
            return Err(IntentError::WrongVersion);
        }
        if self.name.is_empty()
            || !self.name.split('-').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            })
        {
            return Err(IntentError::InvalidName);
        }
        Version::parse(&self.release_version).map_err(|_| IntentError::InvalidReleaseVersion)?;
        if !hex_lower(&self.event_id, 32) {
            return Err(IntentError::InvalidEventId);
        }
        if self.stage != format!(".submit-{}", self.event_id) {
            return Err(IntentError::InvalidStage);
        }
        if self.stage_identity[1] == 0 {
            return Err(IntentError::InvalidStageIdentity);
        }
        if !hex_lower(&self.metadata_sha256, 64) {
            return Err(IntentError::InvalidMetadataDigest);
        }
        if self.metadata_bytes == 0 {
            return Err(IntentError::InvalidMetadataSize);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const EVENT_ID: &str = "1029384756abcdef1029384756abcdef";

    #[test]
    fn rejects_envelope_and_metadata_mismatch() {
        let expected =
            SubmissionIntent::new("demo", "0.1.0-rc.1", EVENT_ID, [0, 1], b"{ }").unwrap();
        let bytes = expected.encode().unwrap();
        assert_eq!(SubmissionIntent::decode(&bytes).unwrap(), expected);
        assert!(expected.verify_metadata(b"{ }").is_ok());
        assert!(matches!(
            expected.verify_metadata(b"{\n}"),
            Err(IntentError::MetadataMismatch)
        ));

        let raw = std::str::from_utf8(&bytes).unwrap();
        for invalid in [
            raw.replacen("{", "{\"journal_version\": 1, ", 1),
            raw.replacen("{", "{\"path\": \"ignored\", ", 1),
            raw.replace("\"journal_version\": 1", "\"journal_version\": true"),
            raw.replace(".submit-102938", "../submit-102938"),
            raw.replace("\"demo\"", "\"bad/name\""),
            raw.replace("\"0.1.0-rc.1\"", "\"0.1.0-rc.01\""),
        ] {
            assert!(
                SubmissionIntent::decode(invalid.as_bytes()).is_err(),
                "{invalid}"
            );
        }
        assert!(matches!(
            SubmissionIntent::decode(&[b' '; MAX_JOURNAL_BYTES + 1]),
            Err(IntentError::Oversize)
        ));
    }
}
