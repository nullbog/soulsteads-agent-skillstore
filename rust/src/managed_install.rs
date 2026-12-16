//! Linux managed installation and offline rollback over Python-format receipts
//! and replacement journals. No harness configuration is edited or executed.
//! Legacy layout migration and unsupported transactions are left for Python.

use crate::{
    audit_log::strict_json,
    install_layout::{InstallationLayout, LockedLayout},
    package::{unpack, Tree},
    package_stage::stage_package,
    package_tree::read_tree_at,
    registry::Registry,
    validation,
};
use rustix::{
    fd::{AsFd, OwnedFd},
    fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags},
    io::Errno,
};
use serde_json::{json, Value};
use std::{
    error::Error,
    fmt,
    fs::File,
    io::{Read, Write},
    path::Path,
};

const MAX_STATE_BYTES: usize = 16 * 1024 * 1024;
const STATE: &str = "state.json";
const TRANSACTION: &str = "transaction.json";

#[derive(Debug)]
pub enum ManagedError {
    Message(String),
    Io(&'static str, std::io::Error),
    Json(serde_json::Error),
    Layout(crate::install_layout::LayoutError),
    Registry(crate::registry::RegistryError),
    Remote(Box<crate::remote_client::RemoteError>),
    Package(crate::package::PackageError),
    ReadTree(crate::package_tree::TreeError),
    Stage(crate::package_stage::StageError),
}
impl fmt::Display for ManagedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(message) => f.write_str(message),
            Self::Io(step, e) => write!(f, "could not {step}: {e}"),
            Self::Json(e) => write!(f, "invalid installation metadata: {e}"),
            Self::Layout(e) => fmt::Display::fmt(e, f),
            Self::Registry(e) => fmt::Display::fmt(e, f),
            Self::Remote(e) => fmt::Display::fmt(e, f),
            Self::Package(e) => fmt::Display::fmt(e, f),
            Self::ReadTree(e) => fmt::Display::fmt(e, f),
            Self::Stage(e) => fmt::Display::fmt(e, f),
        }
    }
}
impl Error for ManagedError {}

fn refuse(reason: impl Into<String>) -> ManagedError {
    ManagedError::Message(reason.into())
}
fn step(phase: &'static str) -> impl FnOnce(Errno) -> ManagedError {
    move |error| ManagedError::Io(phase, error.into())
}
fn present(parent: &impl AsFd, name: &str) -> Result<bool, ManagedError> {
    match fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        Err(e) => Err(step("inspect installation entry")(e)),
    }
}
fn open_dir(parent: &impl AsFd, name: &str) -> Result<OwnedFd, ManagedError> {
    fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(step("open managed directory"))
}
fn metadata(parent: &impl AsFd, name: &str) -> Result<Option<(Value, Vec<u8>)>, ManagedError> {
    let fd = match fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(step("open installation metadata")(e)),
    };
    let file = File::from(fd);
    let before = fs::fstat(&file).map_err(step("inspect installation metadata"))?;
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile || before.st_nlink != 1 {
        return Err(refuse("invalid Skillstore metadata file"));
    }
    let mut raw = Vec::new();
    (&file)
        .take((MAX_STATE_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(|e| ManagedError::Io("read installation metadata", e))?;
    if raw.len() > MAX_STATE_BYTES {
        return Err(refuse("installation metadata exceeds its limit"));
    }
    let current = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(step("confirm installation metadata"))?;
    if before.st_dev != current.st_dev
        || before.st_ino != current.st_ino
        || before.st_size != current.st_size
        || before.st_mtime != current.st_mtime
        || before.st_mtime_nsec != current.st_mtime_nsec
    {
        return Err(refuse("installation metadata changed while reading"));
    }
    Ok(Some((strict_json(&raw).map_err(ManagedError::Json)?, raw)))
}
fn random<const N: usize>() -> Result<String, ManagedError> {
    let mut data = [0_u8; N];
    getrandom::fill(&mut data)
        .map_err(|_| refuse("could not name a managed installation change"))?;
    Ok(data.iter().map(|byte| format!("{byte:02x}")).collect())
}
fn now() -> String {
    let t = time::OffsetDateTime::now_utc();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}
fn write_metadata(
    parent: &impl AsFd,
    name: &str,
    value: &Value,
    replace: bool,
) -> Result<(), ManagedError> {
    let temp = format!(".write-{}", random::<12>()?);
    let mut payload = serde_json::to_vec_pretty(value).map_err(ManagedError::Json)?;
    payload.push(b'\n');
    if payload.len() > MAX_STATE_BYTES {
        return Err(refuse("installation metadata exceeds its limit"));
    }
    let fd = fs::openat(
        parent,
        temp.as_str(),
        OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::CREATE | OFlags::EXCL,
        Mode::from_bits_retain(0o600),
    )
    .map_err(step("create staged installation metadata"))?;
    let publish = (|| {
        let mut file = File::from(fd);
        fs::fchmod(&file, Mode::from_bits_retain(0o600))
            .map_err(step("set metadata permissions"))?;
        file.write_all(&payload)
            .map_err(|e| ManagedError::Io("write installation metadata", e))?;
        file.sync_all()
            .map_err(|e| ManagedError::Io("sync installation metadata", e))?;
        if replace {
            fs::renameat(parent, temp.as_str(), parent, name)
                .map_err(step("replace installation metadata"))?;
        } else {
            fs::renameat_with(parent, temp.as_str(), parent, name, RenameFlags::NOREPLACE)
                .map_err(step(
                    "publish new installation metadata without replacing an entry",
                ))?;
        }
        Ok(())
    })();
    if publish.is_err() {
        let _ = fs::unlinkat(parent, temp.as_str(), AtFlags::empty());
    }
    publish?;
    fs::fsync(parent).map_err(step("sync installation metadata name"))
}
fn state(meta: &impl AsFd) -> Result<Value, ManagedError> {
    let data = metadata(meta, STATE)?
        .map(|(value, _)| value)
        .unwrap_or_else(|| json!({"installed": {}, "sessions": {}}));
    let installed = data["installed"]
        .as_object()
        .ok_or_else(|| refuse("invalid installed state"))?;
    if !data["sessions"].is_object() {
        return Err(refuse("invalid registered session state"));
    }
    if let Some(removed) = data.get("removed") {
        let removed = removed
            .as_object()
            .ok_or_else(|| refuse("invalid removed state"))?;
        if removed.keys().any(|name| installed.contains_key(name)) {
            return Err(refuse("invalid overlapping installed and removed state"));
        }
    }
    Ok(data)
}
fn idle(state: &Value) -> Result<(), ManagedError> {
    if state["sessions"].as_object().is_none_or(|m| !m.is_empty()) {
        return Err(refuse(
            "active registered sessions use this target; end them before changing installed skills",
        ));
    }
    Ok(())
}
fn name_check(name: &str) -> Result<(), ManagedError> {
    if name.is_empty()
        || name.len() > 255
        || !name.split('-').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
    {
        return Err(refuse("invalid skill name"));
    }
    Ok(())
}
fn digest_check(receipt: &Value) -> Result<&str, ManagedError> {
    receipt["digest"]
        .as_str()
        .filter(|d| {
            d.strip_prefix("sha256:").is_some_and(|s| {
                s.len() == 64
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
        })
        .ok_or_else(|| refuse("installation receipt has an invalid digest"))
}
fn receipt_check(receipt: &Value, name: &str) -> Result<(), ManagedError> {
    if receipt["name"].as_str() != Some(name)
        || !receipt["store"].is_string()
        || !receipt["version"]
            .as_str()
            .is_some_and(|v| crate::recorded_version::RecordedVersion::parse(v).is_ok())
        || !receipt["provenance"].is_object()
        || !receipt["review"].is_object()
        || receipt["review"]["digest_reviewed"] != receipt["digest"]
    {
        return Err(refuse("invalid installation receipt"));
    }
    digest_check(receipt)?;
    Ok(())
}
fn read_and_verify(
    parent: &impl AsFd,
    name: &str,
    digest: &str,
    subject: &str,
) -> Result<Tree, ManagedError> {
    let files = read_tree_at(open_dir(parent, name)?).map_err(ManagedError::ReadTree)?;
    crate::package::verify_digest(&files, digest, subject).map_err(ManagedError::Package)?;
    Ok(files)
}
fn clean(parent: &impl AsFd, name: &str, previous: Option<&Value>) -> Result<(), ManagedError> {
    if let Some(previous) = previous {
        receipt_check(previous, name)?;
        if read_and_verify(parent, name, digest_check(previous)?, "installed skill").is_err() {
            return Err(refuse(format!("{name} has local changes; preserve them in a separate copy or proposal before replacement")));
        }
    } else if present(parent, name)? {
        return Err(refuse(format!(
            "{name} already exists and is not owned by Skillstore"
        )));
    }
    Ok(())
}
fn backup_suffix(name: &str) -> Option<&str> {
    name.strip_prefix("backup-").filter(|id| {
        id.len() == 24
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}
fn move_new(
    source: &impl AsFd,
    from: &str,
    destination: &impl AsFd,
    to: &str,
) -> Result<(), ManagedError> {
    // Require a directory at the source and refuse any destination collision.
    let from = format!("{from}/");
    fs::renameat_with(
        source,
        from.as_str(),
        destination,
        to,
        RenameFlags::NOREPLACE,
    )
    .map_err(step("move installation tree without replacement"))?;
    fs::fsync(source).map_err(step("sync installation move source"))?;
    fs::fsync(destination).map_err(step("sync installation move destination"))
}

fn replay(layout: &LockedLayout) -> Result<Option<Value>, ManagedError> {
    let meta = layout.metadata();
    let target = layout.target();
    layout.recheck().map_err(ManagedError::Layout)?;
    let Some((tx, raw)) = metadata(meta, TRANSACTION)? else {
        return Ok(None);
    };
    let fields = tx
        .as_object()
        .filter(|m| m.len() == 5 && m.contains_key("previous"))
        .ok_or_else(|| refuse("invalid Skillstore transaction shape"))?;
    let removing = fields.contains_key("removed");
    let name = tx["name"]
        .as_str()
        .ok_or_else(|| refuse("invalid Skillstore transaction skill"))?;
    name_check(name)?;
    let backup = tx["backup"]
        .as_str()
        .filter(|b| backup_suffix(b).is_some())
        .ok_or_else(|| refuse("invalid Skillstore transaction backup"))?;
    let stage = if removing {
        if !tx["stage"].is_null() {
            return Err(refuse("invalid uninstall stage"));
        }
        None
    } else {
        Some(
            tx["stage"]
                .as_str()
                .filter(|s| *s == format!("stage-{}", backup_suffix(backup).unwrap()))
                .ok_or_else(|| refuse("invalid Skillstore transaction stage"))?,
        )
    };
    let receipt = &tx[if removing { "removed" } else { "receipt" }];
    receipt_check(receipt, name)?;
    let previous = (!tx["previous"].is_null()).then(|| &tx["previous"]);
    if removing && previous.is_none() {
        return Err(refuse("uninstall transaction has no previous receipt"));
    }
    if let Some(receipt) = previous {
        receipt_check(receipt, name)?;
    }
    let mut state = state(meta)?;
    idle(&state)?;
    let current = state["installed"].get(name);
    let committed = if removing {
        current.is_none() && state["removed"].get(name) == Some(receipt)
    } else {
        current == Some(receipt)
    };
    if current != previous && !committed {
        return Err(refuse("transaction does not match installed state"));
    }
    let stage = stage
        .map(|s| present(meta, s).map(|exists| exists.then_some(s)))
        .transpose()?
        .flatten();
    let have_backup = present(meta, backup)?;
    if let Some(stage) = stage {
        read_and_verify(meta, stage, digest_check(receipt)?, "staged installation")?;
    }
    if have_backup && previous.is_none() {
        return Err(refuse("unexpected backup during first installation"));
    }
    if !committed && (stage.is_some() || removing) && present(target, name)? {
        clean(target, name, previous)?;
        if have_backup {
            return Err(refuse(
                "both old skill and its backup exist; inspect transaction.json",
            ));
        }
        move_new(target, name, meta, backup)?;
    }
    if let Some(previous) = previous {
        read_and_verify(
            meta,
            backup,
            digest_check(previous)?,
            "previous installation backup",
        )?;
    }
    if let Some(stage) = stage {
        if committed {
            return Err(refuse("staged tree exists after receipt commit"));
        }
        clean(target, name, None)?;
        layout.recheck().map_err(ManagedError::Layout)?;
        move_new(meta, stage, target, name)?;
    }
    clean(target, name, (!removing).then_some(receipt))?;
    fs::fsync(target).map_err(step("sync managed target"))?;
    fs::fsync(meta).map_err(step("sync managed metadata directory"))?;
    if removing {
        state["installed"]
            .as_object_mut()
            .expect("checked installed map")
            .remove(name);
        if state.get("removed").is_none() {
            state["removed"] = json!({});
        }
        state["removed"]
            .as_object_mut()
            .expect("checked removed map")
            .insert(name.into(), receipt.clone());
    } else {
        state["installed"]
            .as_object_mut()
            .expect("checked installed map")
            .insert(name.into(), receipt.clone());
        if let Some(removed) = state.get_mut("removed").and_then(Value::as_object_mut) {
            removed.remove(name);
        }
    }
    write_metadata(meta, STATE, &state, true)?;
    if metadata(meta, TRANSACTION)?
        .as_ref()
        .map(|(_, bytes)| bytes)
        != Some(&raw)
    {
        return Err(refuse(
            "installation transaction changed before it could be cleared",
        ));
    }
    fs::unlinkat(meta, TRANSACTION, AtFlags::empty())
        .map_err(step("clear verified installation transaction"))?;
    fs::fsync(meta).map_err(step("sync cleared installation transaction"))?;
    Ok(Some(receipt.clone()))
}

fn replace(
    layout: &LockedLayout,
    name: &str,
    files: &Tree,
    mut receipt: Value,
) -> Result<Value, ManagedError> {
    name_check(name)?;
    receipt_check(&receipt, name)?;
    let meta = layout.metadata();
    let target = layout.target();
    let state = state(meta)?;
    idle(&state)?;
    let previous = state["installed"].get(name);
    clean(target, name, previous)?;
    if let Some(previous) = previous {
        if ["version", "digest", "store", "provenance", "review"]
            .iter()
            .all(|key| previous[*key] == receipt[*key])
        {
            return Ok(previous.clone());
        }
    }
    let txid = random::<12>()?;
    let stage = format!("stage-{txid}");
    let backup = format!("backup-{txid}");
    let staged = stage_package(meta, &stage, files).map_err(ManagedError::Stage)?;
    let verified = read_tree_at(staged).map_err(ManagedError::ReadTree)?;
    if &verified != files {
        return Err(refuse(
            "staged package does not match the requested installable tree",
        ));
    }
    let retained = previous.or_else(|| state["removed"].get(name));
    let mut history = match retained.and_then(|r| r.get("history")) {
        Some(h) => h
            .as_array()
            .ok_or_else(|| refuse("installation has malformed history"))?
            .clone(),
        None => Vec::new(),
    };
    if let Some(previous) = previous {
        let mut historical = previous.clone();
        historical
            .as_object_mut()
            .expect("receipt validated")
            .remove("history");
        history.push(json!({"receipt": historical, "tree": backup}));
    }
    receipt["installed_at"] = Value::String(now());
    receipt["history"] = json!(history);
    let tx = json!({"name": name, "stage": stage, "backup": backup, "previous": previous, "receipt": receipt});
    layout.recheck().map_err(ManagedError::Layout)?;
    write_metadata(meta, TRANSACTION, &tx, false)?;
    replay(layout)?.ok_or_else(|| refuse("installation journal disappeared"))
}

fn require_reviewed(release: &Value) -> Result<(), ManagedError> {
    if release["status"] != "reviewed"
        || !release["review"].is_object()
        || release["review"]["digest_reviewed"] != release["digest"]
    {
        return Err(refuse(
            "installation requires a reviewed version with its matching reviewed digest",
        ));
    }
    Ok(())
}

pub fn install(
    target: impl AsRef<Path>,
    registry_path: impl AsRef<Path>,
    name: &str,
    version: Option<&str>,
) -> Result<Value, ManagedError> {
    name_check(name)?;
    let registry_path = registry_path.as_ref();
    let registry = Registry::open(registry_path).map_err(ManagedError::Registry)?;
    let release = match version {
        Some(version) => registry.release(name, version),
        None => registry.latest_reviewed(name),
    }
    .map_err(ManagedError::Registry)?;
    require_reviewed(&release)?;
    let version = release["version"]
        .as_str()
        .ok_or_else(|| refuse("release version is missing"))?;
    let expected = digest_check(&release)?;
    let packed = registry
        .package(name, version)
        .map_err(ManagedError::Registry)?;
    let tree = unpack(&packed).map_err(ManagedError::Package)?;
    crate::package::verify_digest(&tree, expected, "download").map_err(ManagedError::Package)?;
    let validation = validation::validate(
        tree.iter().map(|(path, entry)| (path.as_str(), entry)),
        Some(name),
    );
    if !validation.ok {
        return Err(refuse(format!(
            "package failed validation: {}",
            validation.errors.join("; ")
        )));
    }
    let fresh = registry
        .release(name, version)
        .map_err(ManagedError::Registry)?;
    require_reviewed(&fresh)?;
    if fresh["digest"] != release["digest"] {
        return Err(refuse("release changed or was withdrawn during download"));
    }
    let absolute = registry_path
        .canonicalize()
        .map_err(|e| ManagedError::Io("resolve registry location", e))?;
    let absolute = absolute
        .to_str()
        .ok_or_else(|| refuse("registry location is not UTF-8"))?;
    let receipt = json!({"name": name, "version": version, "digest": expected,
        "store": absolute, "provenance": release["provenance"], "review": release["review"]});
    commit_package(target, name, &tree, receipt)
}

fn commit_package(
    target: impl AsRef<Path>,
    name: &str,
    tree: &Tree,
    receipt: Value,
) -> Result<Value, ManagedError> {
    let layout = InstallationLayout::open(target).map_err(ManagedError::Layout)?;
    let guard = layout
        .lock_for_recovery(true)
        .map_err(ManagedError::Layout)?
        .ok_or_else(|| refuse("managed install target disappeared while opening"))?;
    replay(&guard)?;
    replace(&guard, name, tree, receipt)
}

pub fn rollback(
    target: impl AsRef<Path>,
    name: &str,
    version: &str,
) -> Result<Value, ManagedError> {
    name_check(name)?;
    let layout = InstallationLayout::open(target).map_err(ManagedError::Layout)?;
    let guard = layout
        .lock_for_recovery(false)
        .map_err(ManagedError::Layout)?
        .ok_or_else(|| refuse("skill has no local installation history"))?;
    replay(&guard)?;
    let state = state(guard.metadata())?;
    let receipt = state["installed"]
        .get(name)
        .or_else(|| state["removed"].get(name))
        .ok_or_else(|| refuse("skill has no local installation history"))?;
    let entries = receipt["history"]
        .as_array()
        .ok_or_else(|| refuse("installation has malformed history"))?;
    let history = entries
        .iter()
        .rev()
        .find(|entry| entry["receipt"]["version"] == version)
        .ok_or_else(|| refuse("version is not in local recovery history"))?;
    let backup = history["tree"]
        .as_str()
        .filter(|name| backup_suffix(name).is_some())
        .ok_or_else(|| refuse("rollback snapshot name is invalid"))?;
    let record = &history["receipt"];
    receipt_check(record, name)?;
    let files = read_and_verify(
        guard.metadata(),
        backup,
        digest_check(record)?,
        "rollback snapshot",
    )?;
    replace(&guard, name, &files, record.clone())
}

pub fn recover(target: impl AsRef<Path>) -> Result<Option<Value>, ManagedError> {
    let layout = InstallationLayout::open(target).map_err(ManagedError::Layout)?;
    let Some(guard) = layout
        .lock_for_recovery(false)
        .map_err(ManagedError::Layout)?
    else {
        return Ok(None);
    };
    replay(&guard)
}

pub fn uninstall(target: impl AsRef<Path>, name: &str) -> Result<Value, ManagedError> {
    name_check(name)?;
    let layout = InstallationLayout::open(target).map_err(ManagedError::Layout)?;
    let Some(guard) = layout
        .lock_for_recovery(false)
        .map_err(ManagedError::Layout)?
    else {
        if layout.target_path().join(name).symlink_metadata().is_ok() {
            return Err(refuse(format!(
                "{name} already exists and is not owned by Skillstore"
            )));
        }
        return Err(refuse("skill is not installed"));
    };
    replay(&guard)?;
    let state = state(guard.metadata())?;
    idle(&state)?;
    let previous = state["installed"].get(name);
    clean(guard.target(), name, previous)?;
    let Some(previous) = previous else {
        return state["removed"]
            .get(name)
            .cloned()
            .ok_or_else(|| refuse("skill is not installed"));
    };
    let backup = format!("backup-{}", random::<12>()?);
    let mut archived = previous.clone();
    archived
        .as_object_mut()
        .expect("checked receipt")
        .remove("history");
    let mut receipt = previous.clone();
    let history = receipt["history"]
        .as_array_mut()
        .ok_or_else(|| refuse("installation has malformed history"))?;
    history.push(json!({"receipt": archived, "tree": backup}));
    receipt["removed_at"] = json!(now());
    let tx = json!({"name": name, "stage": null, "backup": backup, "previous": previous, "removed": receipt});
    guard.recheck().map_err(ManagedError::Layout)?;
    write_metadata(guard.metadata(), TRANSACTION, &tx, false)?;
    replay(&guard)?.ok_or_else(|| refuse("uninstall journal disappeared"))
}

pub fn status(target: impl AsRef<Path>, recover_pending: bool) -> Result<Value, ManagedError> {
    let layout = InstallationLayout::open(target).map_err(ManagedError::Layout)?;
    let pending = if recover_pending {
        layout.lock_for_recovery(false)
    } else {
        layout.lock(false)
    };
    let Some(guard) = pending.map_err(ManagedError::Layout)? else {
        return Ok(json!({"target": layout.target_path(), "installed": [], "sessions": {}}));
    };
    if recover_pending {
        replay(&guard)?;
    }
    let state = state(guard.metadata())?;
    let installed = state["installed"]
        .as_object()
        .expect("checked installed map")
        .iter()
        .map(|(name, receipt)| {
            let mut shown = receipt.clone();
            let local = name_check(name)
                .and_then(|()| clean(guard.target(), name, Some(receipt)))
                .map_or_else(|err| err.to_string(), |()| "clean".into());
            if let Some(map) = shown.as_object_mut() {
                map.insert("local".into(), json!(local));
            }
            shown
        })
        .collect::<Vec<_>>();
    let mut result = json!({"target": layout.target_path(), "installed": installed, "sessions": state["sessions"]});
    if let Some(removed) = state["removed"]
        .as_object()
        .filter(|items| !items.is_empty())
    {
        result["removed"] = json!(removed.values().collect::<Vec<_>>());
    }
    Ok(result)
}

pub fn session_begin(target: impl AsRef<Path>, label: &str) -> Result<Value, ManagedError> {
    let layout = InstallationLayout::open(target).map_err(ManagedError::Layout)?;
    let guard = layout
        .lock_for_recovery(true)
        .map_err(ManagedError::Layout)?
        .ok_or_else(|| refuse("installation target disappeared"))?;
    replay(&guard)?;
    let mut state = state(guard.metadata())?;
    let versions = state["installed"]
        .as_object()
        .expect("checked installed map")
        .iter()
        .map(|(name, receipt)| {
            (
                name.clone(),
                json!({"version": receipt["version"], "digest": receipt["digest"]}),
            )
        })
        .collect::<serde_json::Map<String, Value>>();
    let token = random::<16>()?;
    let row = json!({"label": label, "started": now(), "versions": versions});
    let sessions = state["sessions"]
        .as_object_mut()
        .expect("checked session map");
    if sessions.contains_key(&token) {
        return Err(refuse("could not allocate a unique session token"));
    }
    sessions.insert(token.clone(), row.clone());
    guard.recheck().map_err(ManagedError::Layout)?;
    write_metadata(guard.metadata(), STATE, &state, true)?;
    let mut result = row;
    result["session"] = json!(token);
    Ok(result)
}

pub fn session_end(target: impl AsRef<Path>, token: &str) -> Result<Value, ManagedError> {
    let layout = InstallationLayout::open(target).map_err(ManagedError::Layout)?;
    let Some(guard) = layout
        .lock_for_recovery(false)
        .map_err(ManagedError::Layout)?
    else {
        return Err(refuse("session is not registered"));
    };
    replay(&guard)?;
    let mut state = state(guard.metadata())?;
    if state["sessions"]
        .as_object_mut()
        .expect("checked session map")
        .remove(token)
        .is_none()
    {
        return Err(refuse("session is not registered"));
    }
    guard.recheck().map_err(ManagedError::Layout)?;
    write_metadata(guard.metadata(), STATE, &state, true)?;
    Ok(json!({"ended": token}))
}

pub fn preview(
    target: impl AsRef<Path>,
    registry_path: impl AsRef<Path>,
    name: &str,
    version: Option<&str>,
    recover_pending: bool,
) -> Result<Value, ManagedError> {
    name_check(name)?;
    let registry = Registry::open(registry_path).map_err(ManagedError::Registry)?;
    let release = match version {
        Some(version) => registry.release(name, version),
        None => registry.latest_reviewed(name),
    }
    .map_err(ManagedError::Registry)?;
    require_reviewed(&release)?;
    let version = release["version"]
        .as_str()
        .ok_or_else(|| refuse("release version is missing"))?;
    let archive = registry
        .package(name, version)
        .map_err(ManagedError::Registry)?;
    let after = unpack(&archive).map_err(ManagedError::Package)?;
    crate::package::verify_digest(&after, digest_check(&release)?, "download")
        .map_err(ManagedError::Package)?;
    let report = validation::validate(
        after.iter().map(|(path, entry)| (path.as_str(), entry)),
        Some(name),
    );
    if !report.ok {
        return Err(refuse(format!(
            "package failed validation: {}",
            report.errors.join("; ")
        )));
    }
    preview_package(target, name, &after, release, recover_pending)
}

fn preview_package(
    target: impl AsRef<Path>,
    name: &str,
    after: &Tree,
    release: Value,
    recover_pending: bool,
) -> Result<Value, ManagedError> {
    let layout = InstallationLayout::open(target).map_err(ManagedError::Layout)?;
    let guard = if recover_pending {
        layout.lock_for_recovery(false)
    } else {
        layout.lock(false)
    }
    .map_err(ManagedError::Layout)?;
    let (old, before) = if let Some(guard) = guard {
        if recover_pending {
            replay(&guard)?;
        }
        let data = state(guard.metadata())?;
        let current = data["installed"].get(name);
        clean(guard.target(), name, current)?;
        let before = match current {
            Some(current) => read_and_verify(
                guard.target(),
                name,
                digest_check(current)?,
                "current installation",
            )?,
            None => Tree::new(),
        };
        (current.cloned(), before)
    } else {
        match layout.target_path().join(name).symlink_metadata() {
            Ok(_) => {
                return Err(refuse(format!(
                    "{name} already exists and is not owned by Skillstore"
                )))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(ManagedError::Io("inspect unmanaged installation path", err)),
        }
        (None, Tree::new())
    };
    let mut diff = serde_json::to_value(crate::diff::diff_trees(&before, after, "old", "new"))
        .map_err(ManagedError::Json)?;
    diff["release"] = release;
    diff["current"] = json!(old);
    Ok(diff)
}

fn remote_package(
    remote: &crate::remote_client::RemoteClient,
    name: &str,
    version: Option<&str>,
) -> Result<(Value, Tree), ManagedError> {
    name_check(name)?;
    let release = remote
        .call("release", json!({"name": name, "version": version}))
        .map_err(|e| ManagedError::Remote(Box::new(e)))?;
    if release["name"] != name {
        return Err(refuse("registry returned a different skill"));
    }
    require_reviewed(&release)?;
    let version = release["version"]
        .as_str()
        .ok_or_else(|| refuse("release version is missing"))?;
    let archive = remote
        .package(name, version)
        .map_err(|e| ManagedError::Remote(Box::new(e)))?;
    let tree = unpack(&archive).map_err(ManagedError::Package)?;
    crate::package::verify_digest(&tree, digest_check(&release)?, "download")
        .map_err(ManagedError::Package)?;
    let report = validation::validate(
        tree.iter().map(|(path, file)| (path.as_str(), file)),
        Some(name),
    );
    if !report.ok {
        return Err(refuse(format!(
            "package failed validation: {}",
            report.errors.join("; ")
        )));
    }
    Ok((release, tree))
}

pub fn install_remote(
    target: impl AsRef<Path>,
    remote: &crate::remote_client::RemoteClient,
    name: &str,
    version: Option<&str>,
) -> Result<Value, ManagedError> {
    let (release, tree) = remote_package(remote, name, version)?;
    let version = release["version"]
        .as_str()
        .ok_or_else(|| refuse("release version is missing"))?;
    let fresh = remote
        .call("release", json!({"name": name, "version": version}))
        .map_err(|e| ManagedError::Remote(Box::new(e)))?;
    require_reviewed(&fresh)?;
    if fresh["name"] != name || fresh["version"] != version || fresh["digest"] != release["digest"]
    {
        return Err(refuse("release changed or was withdrawn during download"));
    }
    let receipt = json!({"name": name, "version": version, "digest": release["digest"],
        "store": remote.location(), "provenance": release["provenance"], "review": release["review"]});
    commit_package(target, name, &tree, receipt)
}

pub fn preview_remote(
    target: impl AsRef<Path>,
    remote: &crate::remote_client::RemoteClient,
    name: &str,
    version: Option<&str>,
    recover_pending: bool,
) -> Result<Value, ManagedError> {
    let (release, tree) = remote_package(remote, name, version)?;
    preview_package(target, name, &tree, release, recover_pending)
}
