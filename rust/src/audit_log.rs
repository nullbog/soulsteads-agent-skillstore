//! Durable local audit event receipts for a caller holding the registry's
//! exclusive writer lock. This module does not acquire or release that lock.
//! It does not replay the transaction itself or verify the whole audit chain.

use crate::audit::entry_hash;
use rustix::{
    fd::{AsFd, OwnedFd},
    fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags, Stat},
    io::Errno,
};
use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Map, Value};
use std::{
    error::Error,
    fmt,
    fs::File,
    io::{Read, Write},
};

const AUDIT: &str = "audit.jsonl";
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const PRIVATE: Mode = Mode::from_bits_retain(0o600);

#[derive(Debug)]
pub enum AuditLogError {
    Invalid(&'static str),
    Io(&'static str, std::io::Error),
    PublishedButNotSynced(std::io::Error),
}

impl fmt::Display for AuditLogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(msg) => f.write_str(msg),
            Self::Io(step, error) => write!(f, "audit {step}: {error}"),
            Self::PublishedButNotSynced(error) => write!(
                f,
                "audit entry was published but registry directory sync failed: {error}"
            ),
        }
    }
}
impl Error for AuditLogError {}

fn step(name: &'static str) -> impl FnOnce(Errno) -> AuditLogError {
    move |e| AuditLogError::Io(name, e.into())
}

fn same(a: &Stat, b: &Stat) -> bool {
    a.st_dev == b.st_dev
        && a.st_ino == b.st_ino
        && a.st_mode == b.st_mode
        && a.st_nlink == b.st_nlink
        && a.st_size == b.st_size
        && a.st_mtime == b.st_mtime
        && a.st_mtime_nsec == b.st_mtime_nsec
}

fn current(root: &impl AsFd) -> Result<Option<Stat>, AuditLogError> {
    match fs::statat(root, AUDIT, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(step("inspect log")(error)),
    }
}

struct Snapshot {
    before: Option<Stat>,
    file: Option<File>,
    bytes: Vec<u8>,
}

impl Snapshot {
    fn read(root: &impl AsFd) -> Result<Self, AuditLogError> {
        let Some(before) = current(root)? else {
            return Ok(Self {
                before: None,
                file: None,
                bytes: vec![],
            });
        };
        if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile
            || before.st_nlink != 1
            || before.st_mode & 0o077 != 0
        {
            return Err(AuditLogError::Invalid(
                "audit.jsonl is not a private regular file",
            ));
        }
        if !u64::try_from(before.st_size).is_ok_and(|size| size <= MAX_BYTES) {
            return Err(AuditLogError::Invalid(
                "audit.jsonl exceeds its maximum size",
            ));
        }
        let fd = fs::openat(
            root,
            AUDIT,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(step("open log"))?;
        let opened = fs::fstat(&fd).map_err(step("inspect open log"))?;
        if !same(&before, &opened) {
            return Err(AuditLogError::Invalid(
                "audit.jsonl changed while it was opened",
            ));
        }
        let file = File::from(fd);
        let mut bytes = Vec::new();
        (&file)
            .take(before.st_size as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| AuditLogError::Io("read log", e))?;
        let snapshot = Self {
            before: Some(before),
            file: Some(file),
            bytes,
        };
        if snapshot.bytes.len() != opened.st_size as usize {
            return Err(AuditLogError::Invalid(
                "audit log changed size while it was read",
            ));
        }
        snapshot.check_current(root)?;
        Ok(snapshot)
    }

    fn check_current(&self, root: &impl AsFd) -> Result<(), AuditLogError> {
        let current = current(root)?;
        let unchanged = match (&self.before, &self.file, current) {
            (None, None, None) => true,
            (Some(before), Some(file), Some(path)) => {
                let opened = fs::fstat(file).map_err(step("reinspect open log"))?;
                same(before, &opened) && same(before, &path)
            }
            _ => false,
        };
        if !unchanged {
            return Err(AuditLogError::Invalid(
                "audit.jsonl changed while it was read",
            ));
        }
        Ok(())
    }

    fn scan(&self, expected: &Value) -> Result<(Option<Value>, Option<Value>), AuditLogError> {
        let id = validate_expected(expected)?;
        let mut found = None;
        let mut last = None;
        for raw in self.bytes.split(|&b| b == b'\n') {
            if raw.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            let Strict(entry) = serde_json::from_slice::<Strict>(raw)
                .map_err(|_| AuditLogError::Invalid("malformed audit entry"))?;
            if !entry.is_object() {
                return Err(AuditLogError::Invalid("audit entry must contain an object"));
            }
            if id.is_some() && entry.get("event_id").and_then(Value::as_str) == id {
                if found.is_some() {
                    return Err(AuditLogError::Invalid(
                        "submission audit event id is not unique",
                    ));
                }
                let actual = json!({
                    "event_id": entry.get("event_id"),
                    "actor": { "actor": entry.get("actor"), "kind": entry.get("actor_kind"),
                               "authenticated": entry.get("authenticated") },
                    "action": entry.get("action"),
                    "subject": entry.get("subject"),
                    "details": entry.get("details"),
                });
                if &actual != expected || !hash_matches(&entry) {
                    return Err(AuditLogError::Invalid(
                        "submission audit event does not match its journal",
                    ));
                }
                found = Some(entry.clone());
            }
            last = Some(entry);
        }
        Ok((found, last))
    }

    fn sync_existing(&self, root: &impl AsFd) -> Result<(), AuditLogError> {
        let file = self
            .file
            .as_ref()
            .ok_or(AuditLogError::Invalid("audit receipt disappeared"))?;
        file.sync_all()
            .map_err(|e| AuditLogError::Io("sync receipt file", e))?;
        self.check_current(root)?;
        fs::fsync(root).map_err(step("sync receipt directory"))
    }
}

fn hash_matches(entry: &Value) -> bool {
    entry_hash(entry)
        .is_ok_and(|hash| entry.get("hash").and_then(Value::as_str) == Some(hash.as_str()))
}

fn validate_expected(event: &Value) -> Result<Option<&str>, AuditLogError> {
    let invalid = || AuditLogError::Invalid("invalid expected submission audit event");
    let body = event.as_object().ok_or_else(invalid)?;
    let id = match body.get("event_id") {
        Some(Value::Null) => None,
        Some(Value::String(id))
            if id.len() == 32
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')) =>
        {
            Some(id.as_str())
        }
        Some(Value::String(id))
            if body.get("action").and_then(Value::as_str) == Some("version.approved")
                && body
                    .get("details")
                    .and_then(|details| details.get("source"))
                    .and_then(Value::as_str)
                    == Some("tracked_submission")
                && id.strip_prefix("tracked-approval-").is_some_and(|suffix| {
                    suffix.len() == 32
                        && suffix
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                }) =>
        {
            Some(id.as_str())
        }
        _ => return Err(invalid()),
    };
    let actor = body
        .get("actor")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    if body.len() != 5
        || actor.len() != 3
        || !body.get("action").is_some_and(Value::is_string)
        || !body.get("subject").is_some_and(Value::is_string)
        || !body.get("details").is_some_and(Value::is_object)
        || !actor.get("actor").is_some_and(Value::is_string)
        || !actor.get("kind").is_some_and(Value::is_string)
        || !actor.get("authenticated").is_some_and(Value::is_boolean)
    {
        return Err(invalid());
    }
    Ok(id)
}

/// Locate and durably sync the unique matching receipt. Caller holds the write lock.
pub fn sync_matching_submission_audit(
    locked_root: &impl AsFd,
    expected: &Value,
) -> Result<bool, AuditLogError> {
    if validate_expected(expected)?.is_none() {
        return Err(AuditLogError::Invalid(
            "a matching audit receipt requires an event ID",
        ));
    }
    let snapshot = Snapshot::read(locked_root)?;
    let (found, _) = snapshot.scan(expected)?;
    if found.is_some() {
        snapshot.sync_existing(locked_root)?;
        return Ok(true);
    }
    Ok(false)
}

/// Append a receipt, or return the exact existing receipt after verifying it.
/// Caller holds the write lock; `now_utc` is the caller's Python-format UTC clock.
pub fn append_event(
    locked_root: &impl AsFd,
    expected: &Value,
    now_utc: &str,
) -> Result<Value, AuditLogError> {
    let snapshot = Snapshot::read(locked_root)?;
    let (found, last) = snapshot.scan(expected)?;
    if let Some(entry) = found {
        snapshot.sync_existing(locked_root)?;
        return Ok(entry);
    }
    let (seq, prev) = match last.as_ref() {
        None => (0, "0".repeat(64)),
        Some(entry) if hash_matches(entry) => (
            entry
                .get("seq")
                .and_then(Value::as_u64)
                .and_then(|n| n.checked_add(1))
                .ok_or(AuditLogError::Invalid("invalid audit tail sequence"))?,
            entry["hash"].as_str().expect("hash was matched").to_owned(),
        ),
        Some(_) => return Err(AuditLogError::Invalid("invalid audit tail hash")),
    };
    let mut entry = json!({
        "seq": seq, "at": now_utc,
        "actor": expected["actor"]["actor"], "actor_kind": expected["actor"]["kind"],
        "authenticated": expected["actor"]["authenticated"],
        "action": expected["action"], "subject": expected["subject"],
        "details": expected["details"], "prev": prev, "event_id": expected["event_id"],
    });
    let hash =
        entry_hash(&entry).map_err(|_| AuditLogError::Invalid("invalid audit entry hash input"))?;
    entry["hash"] = Value::String(hash);
    let row = serde_json::to_vec(&entry)
        .map_err(|_| AuditLogError::Invalid("cannot encode audit entry"))?;
    if snapshot.bytes.len() as u64 + row.len() as u64 + 2 > MAX_BYTES {
        return Err(AuditLogError::Invalid(
            "audit.jsonl exceeds its maximum size",
        ));
    }
    let mut random = [0_u8; 12];
    getrandom::fill(&mut random)
        .map_err(|_| AuditLogError::Invalid("cannot name staged audit file"))?;
    let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
    let stage = format!(".audit-{suffix}");
    let fd: OwnedFd = fs::openat(
        locked_root,
        stage.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        PRIVATE,
    )
    .map_err(step("create staged replacement"))?;
    let publish = (|| {
        fs::fchmod(&fd, PRIVATE).map_err(step("set replacement permissions"))?;
        let mut file = File::from(fd);
        file.write_all(&snapshot.bytes)
            .map_err(|e| AuditLogError::Io("copy old rows", e))?;
        if !snapshot.bytes.is_empty() && !snapshot.bytes.ends_with(b"\n") {
            file.write_all(b"\n")
                .map_err(|e| AuditLogError::Io("terminate previous row", e))?;
        }
        file.write_all(&row)
            .and_then(|()| file.write_all(b"\n"))
            .map_err(|e| AuditLogError::Io("write receipt", e))?;
        file.sync_all()
            .map_err(|e| AuditLogError::Io("sync replacement", e))?;
        snapshot.check_current(locked_root)?;
        if snapshot.before.is_none() {
            fs::renameat_with(
                locked_root,
                stage.as_str(),
                locked_root,
                AUDIT,
                RenameFlags::NOREPLACE,
            )
            .map_err(step("publish new log"))?;
        } else {
            fs::renameat(locked_root, stage.as_str(), locked_root, AUDIT)
                .map_err(step("replace existing log"))?;
        }
        Ok(())
    })();
    if let Err(error) = publish {
        let _ = fs::unlinkat(locked_root, stage.as_str(), AtFlags::empty());
        return Err(error);
    }
    fs::fsync(locked_root).map_err(|e| AuditLogError::PublishedButNotSynced(e.into()))?;
    Ok(entry)
}

/// Ensure a durable receipt under an exclusive writer lock. An already
/// published submission cannot reconstruct a missing receipt.
pub fn ensure_submission_audit(
    locked_root: &impl AsFd,
    expected: &Value,
    allow_append: bool,
    now_utc: &str,
) -> Result<(), AuditLogError> {
    if sync_matching_submission_audit(locked_root, expected)? {
        return Ok(());
    }
    if !allow_append {
        return Err(AuditLogError::Invalid(
            "published submission has no durable matching audit event",
        ));
    }
    append_event(locked_root, expected, now_utc)?;
    if !sync_matching_submission_audit(locked_root, expected)? {
        return Err(AuditLogError::Invalid(
            "submission audit event was not durably published",
        ));
    }
    Ok(())
}

pub(crate) fn strict_json(raw: &[u8]) -> Result<Value, serde_json::Error> {
    serde_json::from_slice::<Strict>(raw).map(|Strict(value)| value)
}

struct Strict(Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct StrictVisitor;
        impl<'de> Visitor<'de> for StrictVisitor {
            type Value = Strict;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON without duplicate keys")
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Strict, E> {
                Ok(Strict(Value::Null))
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Strict, E> {
                serde_json::Number::from_f64(v)
                    .map(|n| Strict(n.into()))
                    .ok_or_else(|| E::custom("nonfinite JSON number"))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Strict, A::Error> {
                let mut out = Vec::new();
                while let Some(Strict(item)) = a.next_element()? {
                    out.push(item);
                }
                Ok(Strict(out.into()))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Strict, A::Error> {
                let mut out = Map::new();
                while let Some((key, Strict(value))) = a.next_entry()? {
                    if out.insert(key, value).is_some() {
                        return Err(A::Error::custom("duplicate JSON key"));
                    }
                }
                Ok(Strict(Value::Object(out)))
            }
        }
        d.deserialize_any(StrictVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: &str) -> Value {
        json!({"event_id":id,"actor":{"actor":"zoë","kind":"human","authenticated":false},
            "action":"skill.submit","subject":"demo@1.0.0","details":{"digest":"sha256:demo"}})
    }

    #[test]
    fn appends_once_and_verifies_existing_exact_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let root = File::open(dir.path()).unwrap();
        let event = event("11111111111111111111111111111111");
        assert!(!sync_matching_submission_audit(&root, &event).unwrap());
        assert!(ensure_submission_audit(&root, &event, false, "2026-12-16T00:00:00Z").is_err());
        ensure_submission_audit(&root, &event, true, "2026-12-16T00:00:00Z").unwrap();
        let raw = std::fs::read(dir.path().join(AUDIT)).unwrap();
        let entry = append_event(&root, &event, "2026-12-16T23:00:00Z").unwrap();
        assert_eq!(entry["at"], "2026-12-16T00:00:00Z");
        assert_eq!(entry["hash"], entry_hash(&entry).unwrap());
        assert_eq!(
            entry["hash"],
            "4c43e1eaa745e4e096586499a0a038cef69f156cf7167708e1d9db05edbb2260"
        );
        assert_eq!(raw, std::fs::read(dir.path().join(AUDIT)).unwrap());
        let mut wrong = event.clone();
        wrong["subject"] = "different".into();
        assert!(sync_matching_submission_audit(&root, &wrong).is_err());
        let mut dup = File::options()
            .append(true)
            .open(dir.path().join(AUDIT))
            .unwrap();
        dup.write_all(&raw).unwrap();
        assert!(matches!(
            sync_matching_submission_audit(&root, &event),
            Err(AuditLogError::Invalid(
                "submission audit event id is not unique"
            ))
        ));
    }

    #[test]
    fn rejects_duplicate_json_keys_even_on_unrelated_rows() {
        assert!(serde_json::from_str::<Strict>(r#"{"actor":{"kind":1,"kind":2}}"#).is_err());
    }
}
