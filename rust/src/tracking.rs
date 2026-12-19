//! Private, registry-independent snapshot history using the Python archive name
//! and receipt format. Compression/path extraction stay in the shared Hermes
//! archive implementation; a snapshot is not a registry package or release.
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, Mode, OFlags},
    process::geteuid,
};
use serde_json::{json, Value};
use std::{fmt, io, path::Path};
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time};

const PREFIX: &str = "snapshot-";
const SUFFIX: &str = ".tar.gz";
const MAX_DIRECTORY_ENTRIES: usize = 20_000;
const MAX_ARCHIVE_BYTES: u64 = 576 * 1024 * 1024;

#[derive(Debug)]
pub struct TrackingError {
    pub code: &'static str,
    pub message: String,
}

impl TrackingError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn bad_id() -> Self {
        Self::new("usage_error", "use an exact snapshot ID from tracking list")
    }
}

impl fmt::Display for TrackingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TrackingError {}

impl From<rustix::io::Errno> for TrackingError {
    fn from(error: rustix::io::Errno) -> Self {
        Self::from(io::Error::from(error))
    }
}

impl From<io::Error> for TrackingError {
    fn from(error: io::Error) -> Self {
        Self::new("io_or_data_error", error.to_string())
    }
}

fn canonical_parts<'a>(path: &'a Path, label: &str) -> Result<&'a str, TrackingError> {
    let path = path
        .to_str()
        .ok_or_else(|| TrackingError::new("io_or_data_error", format!("{label} must be UTF-8")))?;
    let parts = path.strip_prefix('/').ok_or_else(|| {
        TrackingError::new(
            "io_or_data_error",
            format!("{label} must be an absolute path"),
        )
    })?;
    if parts.split('/').any(|part| matches!(part, "" | "." | "..")) || path.contains('\0') {
        return Err(TrackingError::new(
            "io_or_data_error",
            format!("{label} must use a canonical absolute path"),
        ));
    }
    Ok(path)
}

fn disjoint(left: &Path, right: &Path) -> Result<(), TrackingError> {
    if left.starts_with(right) || right.starts_with(left) {
        return Err(TrackingError::new(
            "usage_error",
            "the snapshot directory must be separate from skills and recovery directories",
        ));
    }
    Ok(())
}

fn open_absolute_directory(path: &Path) -> Result<OwnedFd, TrackingError> {
    let path = canonical_parts(path, "snapshot directory")?;
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW;
    let mut current = fs::open("/", flags, Mode::empty())?;
    for part in path[1..].split('/') {
        current = fs::openat(&current, part, flags, Mode::empty())?;
    }
    Ok(current)
}

fn private_directory(directory: &OwnedFd) -> Result<fs::Stat, TrackingError> {
    let metadata = fs::fstat(directory)?;
    if metadata.st_uid != geteuid().as_raw() || metadata.st_mode & 0o077 != 0 {
        return Err(TrackingError::new(
            "io_or_data_error",
            "output parent must be an operator-owned private directory",
        ));
    }
    Ok(metadata)
}

fn timestamps(time: OffsetDateTime) -> (String, String) {
    let date = time.date();
    let (year, month, day) = (date.year(), u8::from(date.month()), date.day());
    let (hour, minute, second, micro) = time.to_hms_micro();
    let stamp = format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}{micro:06}Z");
    let fraction = if micro == 0 {
        String::new()
    } else {
        format!(".{micro:06}")
    };
    let iso =
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}{fraction}+00:00");
    (stamp, iso)
}

fn parse_snapshot(snapshot: &str) -> Result<(String, &str), TrackingError> {
    if !snapshot.is_ascii()
        || snapshot.len() != 87
        || &snapshot[8..9] != "T"
        || &snapshot[21..23] != "Z-"
    {
        return Err(TrackingError::bad_id());
    }
    let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    let digest = &snapshot[23..];
    if !digits(&snapshot[..8])
        || !digits(&snapshot[9..21])
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(TrackingError::bad_id());
    }
    let number = |from, to| {
        snapshot[from..to]
            .parse::<u32>()
            .map_err(|_| TrackingError::bad_id())
    };
    let year = number(0, 4)?;
    if year == 0 {
        return Err(TrackingError::bad_id());
    }
    let month = Month::try_from(number(4, 6)? as u8).map_err(|_| TrackingError::bad_id())?;
    let date = Date::from_calendar_date(year as i32, month, number(6, 8)? as u8)
        .map_err(|_| TrackingError::bad_id())?;
    let time = Time::from_hms_micro(
        number(9, 11)? as u8,
        number(11, 13)? as u8,
        number(13, 15)? as u8,
        number(15, 21)?,
    )
    .map_err(|_| TrackingError::bad_id())?;
    let (_, iso) = timestamps(PrimitiveDateTime::new(date, time).assume_utc());
    Ok((iso, digest))
}

pub fn list_snapshots(directory: &Path) -> Result<Value, TrackingError> {
    let dir = open_absolute_directory(directory)?;
    let opened = private_directory(&dir)?;
    let (mut rows, mut invalid) = (vec![], vec![]);
    for (index, entry) in fs::Dir::read_from(&dir)?
        .filter(|entry| !matches!(entry.as_ref(), Ok(entry) if matches!(entry.file_name().to_bytes(), b"." | b"..")))
        .enumerate()
    {
        if index >= MAX_DIRECTORY_ENTRIES {
            return Err(TrackingError::new("usage_error", "too many entries in snapshot directory"));
        }
        let entry = entry?;
        let name = entry.file_name().to_string_lossy();
        let Some(snapshot) = name.strip_prefix(PREFIX).and_then(|name| name.strip_suffix(SUFFIX)) else {
            continue;
        };
        let (created, digest) = match parse_snapshot(snapshot) {
            Ok(parts) => parts,
            Err(error) => {
                invalid.push(json!({"archive":name,"code":error.code}));
                continue;
            }
        };
        let info = fs::statat(&dir, entry.file_name(), AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(info.st_mode) != FileType::RegularFile ||
            info.st_nlink != 1 || info.st_uid != geteuid().as_raw() || info.st_mode & 0o077 != 0 ||
            info.st_size < 0 || info.st_size as u64 > MAX_ARCHIVE_BYTES {
            return Err(TrackingError::new("integrity_error","unsafe snapshot entry in tracking directory"));
        }
        if info.st_size == 0 {
            invalid.push(json!({"archive":name,"code":"integrity_error"}));
            continue;
        }
        rows.push((snapshot.to_string(), json!({
            "snapshot": snapshot, "created_at": created, "sha256": digest, "size_bytes": info.st_size
        })));
    }
    let current = open_absolute_directory(directory)?;
    let current = private_directory(&current)?;
    let original = private_directory(&dir)?;
    if (opened.st_dev, opened.st_ino) != (current.st_dev, current.st_ino)
        || (opened.st_dev, opened.st_ino) != (original.st_dev, original.st_ino)
    {
        return Err(TrackingError::new(
            "io_or_data_error",
            "snapshot directory binding changed while listing",
        ));
    }
    rows.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    let mut result = json!({"snapshots":rows.into_iter().map(|(_, row)| row).collect::<Vec<_>>()});
    if !invalid.is_empty() {
        result["invalid_snapshots"] = Value::Array(invalid);
    }
    Ok(result)
}

pub fn create_snapshot(directory: &Path, skills_root: &Path) -> Result<Value, TrackingError> {
    let vault = canonical_parts(directory, "snapshot directory")?;
    let skills = canonical_parts(skills_root, "skills root")?;
    disjoint(directory, skills_root)?;
    let (stamp, created) = timestamps(OffsetDateTime::now_utc());
    let mut receipt = crate::hermes_fs::archive_skills(skills, vault, |sha| {
        format!("{PREFIX}{stamp}-{sha}{SUFFIX}")
    })?;
    let digest = receipt
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            TrackingError::new("integrity_error", "snapshot archive receipt has no SHA-256")
        })?;
    receipt["snapshot"] = json!(format!("{stamp}-{digest}"));
    receipt["created_at"] = json!(created);
    Ok(receipt)
}

pub fn restore_snapshot(
    directory: &Path,
    snapshot: &str,
    output: &Path,
) -> Result<Value, TrackingError> {
    let vault = canonical_parts(directory, "snapshot directory")?;
    let output_name = canonical_parts(output, "recovery output")?;
    disjoint(directory, output)?;
    let (_, digest) = parse_snapshot(snapshot)?;
    let archive = format!("{vault}/{PREFIX}{snapshot}{SUFFIX}");
    let mut receipt = crate::hermes_fs::restore_private_archive(&archive, digest, output_name)
        .map_err(|error| match error.kind() {
            io::ErrorKind::AlreadyExists => TrackingError::new(
                "conflict",
                "recovery output already exists; choose a new directory",
            ),
            io::ErrorKind::InvalidData
                if error.to_string() == "skills archive digest does not match" =>
            {
                TrackingError::new(
                    "integrity_error",
                    "archive SHA-256 does not match the expected digest",
                )
            }
            io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => {
                TrackingError::new("validation_failed", error.to_string())
            }
            _ => TrackingError::from(error),
        })?;
    receipt["snapshot"] = json!(snapshot);
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn private(path: &Path) {
        fs::mkdir(path, Mode::from_raw_mode(0o700)).unwrap();
    }

    #[test]
    fn timestamp_parser_matches_python_format_and_rejects_wrong_ids() {
        let id = format!("20240229T120001123456Z-{DIGEST}");
        assert_eq!(
            parse_snapshot(&id).unwrap(),
            ("2024-02-29T12:00:01.123456+00:00".into(), DIGEST)
        );
        let zero = format!("20000101T000000000000Z-{DIGEST}");
        assert_eq!(
            parse_snapshot(&zero).unwrap().0,
            "2000-01-01T00:00:00+00:00"
        );
        for bad in [
            format!("20230229T120001123456Z-{DIGEST}"),
            format!("00000101T000000000000Z-{DIGEST}"),
            format!("20240229T120061123456Z-{DIGEST}"),
            format!("../{id}"),
            id.to_uppercase(),
        ] {
            assert_eq!(parse_snapshot(&bad).unwrap_err().code, "usage_error");
        }
    }

    #[test]
    fn lists_private_snapshots_newest_first_and_reports_empty_entries() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        private(&vault);
        let old = format!("20240201T120001123456Z-{DIGEST}");
        let new = format!("20240229T120001123456Z-{DIGEST}");
        let empty = format!("20240229T130001123456Z-{DIGEST}");
        for (id, data) in [
            (&old, b"old".as_slice()),
            (&new, b"newer".as_slice()),
            (&empty, b"".as_slice()),
        ] {
            let path = vault.join(format!("{PREFIX}{id}{SUFFIX}"));
            std::fs::write(&path, data).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        std::fs::write(vault.join(".partial"), b"ignored").unwrap();
        let listing = list_snapshots(&vault).unwrap();
        assert_eq!(listing["snapshots"][0]["snapshot"], new);
        assert_eq!(listing["snapshots"][0]["size_bytes"], 5);
        assert_eq!(listing["snapshots"][1]["snapshot"], old);
        assert_eq!(listing["invalid_snapshots"][0]["code"], "integrity_error");
        let path = vault.join(format!("{PREFIX}{new}{SUFFIX}"));
        std::fs::remove_file(&path).unwrap();
        symlink(vault.join(".partial"), path).unwrap();
        assert_eq!(list_snapshots(&vault).unwrap_err().code, "integrity_error");
    }
    #[test]
    fn native_tracking_round_trip_and_digest_mismatch() {
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();
        let skills = tmp.path().join("skills-profile");
        let vault = tmp.path().join("vault");
        let recovery = tmp.path().join("recovery");
        for dir in [&skills, &vault, &recovery] {
            private(dir);
        }
        private(&skills.join(".skillstore"));
        std::fs::write(skills.join(".skillstore/metadata"), b"not tracked").unwrap();
        std::fs::write(skills.join("note"), b"archive this").unwrap();
        let backup = create_snapshot(&vault, &skills).unwrap();
        assert_eq!(backup["files"], 1);
        assert_eq!(
            list_snapshots(&vault).unwrap()["snapshots"][0]["snapshot"],
            backup["snapshot"]
        );
        let snapshot = backup["snapshot"].as_str().unwrap();
        assert_eq!(
            restore_snapshot(&vault, snapshot, &vault.join("nested"))
                .unwrap_err()
                .code,
            "usage_error"
        );
        let output = recovery.join("original");
        let restored = restore_snapshot(&vault, snapshot, &output).unwrap();
        assert_eq!(restored["sha256"], backup["sha256"]);
        assert_eq!(
            std::fs::read(output.join("skills/note")).unwrap(),
            b"archive this"
        );
        assert!(!output.join("skills/.skillstore").exists());
        assert_eq!(
            restore_snapshot(&vault, snapshot, &output)
                .unwrap_err()
                .code,
            "conflict"
        );
        let archive = backup["archive"].as_str().unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(archive)
            .unwrap()
            .write_all(b"tampered")
            .unwrap();
        let fresh = recovery.join("tampered");
        assert_eq!(
            restore_snapshot(&vault, snapshot, &fresh).unwrap_err().code,
            "integrity_error"
        );
        assert!(!fresh.exists());
        assert_eq!(std::fs::read(skills.join("note")).unwrap(), b"archive this");
    }
}
