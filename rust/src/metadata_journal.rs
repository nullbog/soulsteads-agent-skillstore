//! Closed reader/writer for the one-release review/withdrawal subset of the
//! legacy Python metadata journal. Does not apply records or append events.

use crate::{audit_log::strict_json, version::Version};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{error::Error, fmt};

pub const MAX_METADATA_JOURNAL: usize = 8 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MetadataRecord {
    data: Value,
    path: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetadataJournal {
    events: [Value; 1],
    records: [MetadataRecord; 1],
}

#[derive(Debug)]
pub enum JournalError {
    TooLarge,
    Json(serde_json::Error),
    Unsupported(&'static str),
}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => f.write_str("metadata journal is too large"),
            Self::Json(err) => write!(f, "malformed or unsupported metadata journal: {err}"),
            Self::Unsupported(err) => write!(f, "unsupported metadata journal: {err}"),
        }
    }
}

impl Error for JournalError {}

fn location(data: &Value) -> Result<(&str, &str), JournalError> {
    let name = data["name"]
        .as_str()
        .ok_or(JournalError::Unsupported("missing skill name"))?;
    if name.len() > 255
        || name.is_empty()
        || !name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
    {
        return Err(JournalError::Unsupported("invalid skill name"));
    }
    let version = data["version"]
        .as_str()
        .ok_or(JournalError::Unsupported("missing release version"))?;
    if version.len() > 255 || Version::parse(version).is_err() {
        return Err(JournalError::Unsupported(
            "invalid or legacy release version",
        ));
    }
    Ok((name, version))
}

impl MetadataJournal {
    pub fn decision(data: Value, event: Value) -> Result<Self, JournalError> {
        let (name, version) = location(&data)?;
        let path = format!("skills/{name}/versions/{version}/release.json");
        let result = Self {
            events: [event],
            records: [MetadataRecord { data, path }],
        };
        result.validate()?;
        Ok(result)
    }

    pub fn decode(raw: &[u8]) -> Result<Self, JournalError> {
        if raw.len() > MAX_METADATA_JOURNAL {
            return Err(JournalError::TooLarge);
        }
        let strict = strict_json(raw).map_err(JournalError::Json)?;
        let result: Self = serde_json::from_value(strict).map_err(JournalError::Json)?;
        result.validate()?;
        Ok(result)
    }

    pub fn encode(&self) -> Result<Vec<u8>, JournalError> {
        self.validate()?;
        let mut result = serde_json::to_vec_pretty(self).map_err(JournalError::Json)?;
        result.push(b'\n');
        if result.len() > MAX_METADATA_JOURNAL {
            return Err(JournalError::TooLarge);
        }
        Ok(result)
    }

    pub fn record(&self) -> &Value {
        &self.records[0].data
    }
    pub fn event(&self) -> &Value {
        &self.events[0]
    }

    fn validate(&self) -> Result<(), JournalError> {
        let data = self.record();
        let (name, version) = location(data)?;
        if self.records[0].path != format!("skills/{name}/versions/{version}/release.json") {
            return Err(JournalError::Unsupported(
                "record points outside its own release",
            ));
        }
        let event = self.event();
        let expected_id = |id: &str| {
            id.len() == 32
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        if !event["event_id"].as_str().is_some_and(expected_id)
            || event["subject"].as_str() != Some(&format!("{name}@{version}"))
            || event.as_object().is_none_or(|map| map.len() != 5)
        {
            return Err(JournalError::Unsupported(
                "invalid or mismatched event envelope",
            ));
        }
        let actor = &event["actor"];
        if actor.as_object().is_none_or(|map| map.len() != 3)
            || !actor["actor"].is_string()
            || !actor["kind"].is_string()
            || !actor["authenticated"].is_boolean()
        {
            return Err(JournalError::Unsupported("invalid actor"));
        }
        let details = &event["details"];
        if !data["digest"].as_str().is_some_and(|d| {
            d.strip_prefix("sha256:").is_some_and(|hash| {
                hash.len() == 64
                    && hash
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
        }) || details["digest"] != data["digest"]
            || !details.as_object().is_some_and(|m| m.len() == 2)
        {
            return Err(JournalError::Unsupported(
                "invalid or mismatched package digest",
            ));
        }
        match (event["action"].as_str(), data["status"].as_str()) {
            (Some("version.approved"), Some("reviewed"))
            | (Some("version.rejected"), Some("rejected")) => {
                let expected = if event["action"] == "version.approved" {
                    "approve"
                } else {
                    "reject"
                };
                let review = &data["review"];
                if review["decision"] != expected
                    || review["reviewer"] != actor["actor"]
                    || review["reviewer_kind"] != actor["kind"]
                    || review["authenticated"] != actor["authenticated"]
                    || !review["reviewed_at"].is_string()
                    || review["digest_reviewed"] != data["digest"]
                    || !details["note"].is_string()
                    || review["note"] != details["note"]
                    || !data["withdrawal"].is_null()
                {
                    return Err(JournalError::Unsupported(
                        "review record disagrees with the event",
                    ));
                }
            }
            (Some("version.withdrawn"), Some("withdrawn")) => {
                let withdrawal = &data["withdrawal"];
                if withdrawal["by"] != actor["actor"]
                    || !withdrawal["at"].is_string()
                    || !details["reason"]
                        .as_str()
                        .is_some_and(|reason| !reason.is_empty())
                    || withdrawal["reason"] != details["reason"]
                {
                    return Err(JournalError::Unsupported(
                        "withdrawal record disagrees with the event",
                    ));
                }
            }
            _ => {
                return Err(JournalError::Unsupported(
                    "not a single review or withdrawal",
                ))
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn restricts_the_record_to_its_release_and_refuses_extra_operations() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let pending = json!({"name":"demo","version":"1.0.0","digest":digest,"status":"reviewed",
            "review":{"decision":"approve","reviewer":"Reviewer","reviewer_kind":"human","authenticated":false,
            "digest_reviewed":digest,"reviewed_at":"2026-12-16T00:00:00Z","note":"fixture"},"withdrawal":null});
        let event = json!({"event_id":"a".repeat(32),"actor":{"actor":"Reviewer","kind":"human","authenticated":false},
            "action":"version.approved","subject":"demo@1.0.0","details":{"digest":digest,"note":"fixture"}});
        let journal = MetadataJournal::decision(pending, event).unwrap();
        let raw = journal.encode().unwrap();
        assert_eq!(
            MetadataJournal::decode(&raw).unwrap().record(),
            journal.record()
        );
        let json = std::str::from_utf8(&raw).unwrap();
        assert!(MetadataJournal::decode(
            json.replace("skills/demo/versions/1.0.0/release.json", "store.json")
                .as_bytes()
        )
        .is_err());
        assert!(MetadataJournal::decode(
            json.replace("version.approved", "proposal.accepted")
                .as_bytes()
        )
        .is_err());
    }
}
