//! One-shot synchronization for an opted-in agent profile and explicit skill list.
//! The journal is shared with the portable helper. Every retained intent pins
//! exact content, an expected revision, and at most one global review version.

mod discovery;
mod resume;

use crate::{
    managed_install, package, package_tree,
    platform::FlockGuard,
    remote_client::{RemoteClient, RemoteError},
    validation,
    version::Version,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::Url;
use rustix::{
    fd::{AsFd, OwnedFd},
    fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags, Stat},
    io::Errno,
    process::geteuid,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    time::Duration,
};

const MAX_METADATA: usize = 1024 * 1024;
// A Python registry can return 200 descriptions of 1024 characters at up to 12 JSON bytes each.
const MAX_HISTORY_RESPONSE: usize = 3 * 1024 * 1024;
const MAX_REVISION: u64 = (1 << 53) - 2;
const MAX_SAVE_CANDIDATES: usize = 8;
const MAX_GENERATED_REVIEWS: usize = 8;
const MAX_SKILLS: usize = 32;
const STATE_FILE: &str = "state.json";
const STATE_DIR: &str = "skillstore-sync";
const DIR_MODE: Mode = Mode::from_bits_retain(0o700);
const FILE_MODE: Mode = Mode::from_bits_retain(0o600);
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    schema: u32,
    profile: PathBuf,
    scope: String,
    root: PathBuf,
    state_dir: PathBuf,
    registry: String,
    owner: String,
    token_file: PathBuf,
    executable: PathBuf,
    skills: BTreeMap<String, Policy>,
    #[serde(default, deserialize_with = "explicit_option")]
    discovery: Option<discovery::Policy>,
    #[serde(default)]
    prepare: bool,
    #[serde(default, deserialize_with = "explicit_option")]
    resume: Option<resume::Request>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    expected_revision: u64,
    #[serde(default, deserialize_with = "explicit_option")]
    review_version: Option<String>,
    #[serde(default, deserialize_with = "explicit_option")]
    review_prefix: Option<String>,
    #[serde(default, deserialize_with = "explicit_option")]
    path: Option<String>,
}

fn explicit_option<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    source: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(source).map(Some)
}

fn nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    source: D,
) -> std::result::Result<Option<T>, D::Error> {
    Option::deserialize(source)
}

fn alternates<'de, D: serde::Deserializer<'de>>(
    source: D,
) -> std::result::Result<Vec<SaveIntent>, D::Error> {
    let entries = Vec::deserialize(source)?;
    if entries.is_empty() {
        return Err(serde::de::Error::custom("save_alternates must be nonempty"));
    }
    Ok(entries)
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    profile: PathBuf,
    scope: String,
    root: PathBuf,
    registry: String,
    owner: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    schema: u32,
    binding: Binding,
    skills: BTreeMap<String, SkillState>,
    #[serde(
        default,
        deserialize_with = "explicit_option",
        skip_serializing_if = "Option::is_none"
    )]
    discovery: Option<discovery::Ledger>,
}

impl State {
    fn current_schema(&self) -> u32 {
        if self.discovery.is_some()
            || self.skills.values().any(|entry| {
                entry
                    .candidates()
                    .any(|intent| intent.review_prefix.is_some())
                    || entry
                        .reviews
                        .values()
                        .any(|review| review.review_prefix.is_some())
            })
        {
            3
        } else if self
            .skills
            .values()
            .any(|entry| !entry.save_alternates.is_empty())
        {
            2
        } else {
            1
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillState {
    initial_revision: u64,
    revision: u64,
    #[serde(deserialize_with = "nullable")]
    digest: Option<String>,
    #[serde(deserialize_with = "nullable")]
    save: Option<SaveIntent>,
    #[serde(
        default,
        deserialize_with = "alternates",
        skip_serializing_if = "Vec::is_empty"
    )]
    save_alternates: Vec<SaveIntent>,
    reviews: BTreeMap<String, ReviewIntent>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveIntent {
    revision: u64,
    digest: String,
    #[serde(deserialize_with = "nullable")]
    version: Option<String>,
    #[serde(
        default,
        deserialize_with = "explicit_option",
        skip_serializing_if = "Option::is_none"
    )]
    review_prefix: Option<String>,
}

impl SaveIntent {
    fn valid_version(&self) -> bool {
        match self.review_prefix.as_deref() {
            Some(prefix) => {
                review_prefix_valid(prefix)
                    && self
                        .version
                        .as_deref()
                        .is_some_and(|version| version == format!("{prefix}.{}", self.revision))
            }
            None => self.version.as_deref().is_none_or(version_valid),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewIntent {
    revision: u64,
    digest: String,
    #[serde(deserialize_with = "nullable")]
    ticket: Option<String>,
    #[serde(
        default,
        deserialize_with = "explicit_option",
        skip_serializing_if = "Option::is_none"
    )]
    review_prefix: Option<String>,
}

#[derive(Deserialize, PartialEq, Eq)]
struct Revision {
    owner: String,
    name: String,
    revision: u64,
    digest: String,
    saved_by: String,
    saved_at: String,
    description: String,
}

#[derive(Deserialize)]
struct Ticket {
    id: String,
    owner: String,
    name: String,
    revision: u64,
    version: String,
    digest: String,
    submitted_by: String,
    submitted_kind: String,
    status: String,
}

fn name_valid(name: &str) -> bool {
    name.len() <= validation::MAX_NAME
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn version_valid(version: &str) -> bool {
    version.len() <= 128 && Version::parse(version).is_ok()
}

fn review_prefix_valid(prefix: &str) -> bool {
    prefix.len() <= 111
        && prefix.contains('-')
        && version_valid(&format!("{prefix}.{MAX_REVISION}"))
}

fn valid_relative(path: &str, depth: usize) -> bool {
    let mut components = path.split('/');
    components.clone().count() <= depth
        && components.all(|part| {
            part.as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
                && part.len() <= 64
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
}

fn hex_string(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn digest_valid(digest: &str) -> bool {
    digest
        .strip_prefix("sha256:")
        .is_some_and(|hex| hex_string(hex, 64))
}

fn strict_path(path: &Path) -> bool {
    path.to_str()
        .and_then(|raw| raw.strip_prefix('/'))
        .is_some_and(|relative| {
            !relative.bytes().any(|b| b < b' ')
                && relative
                    .split('/')
                    .all(|part| !matches!(part, "" | "." | ".."))
        })
}

fn registry_url(raw: &str) -> Result<String> {
    let invalid = "invalid-config";
    let (scheme, suffix) = raw.split_once("://").ok_or(invalid)?;
    let scheme = scheme.to_ascii_lowercase();
    let (authority, path) = suffix.split_once('/').unwrap_or((suffix, ""));
    if !matches!(scheme.as_str(), "https" | "http")
        || authority.contains('@')
        || raw.contains(['?', '#', '\\'])
        || raw.bytes().any(|b| b <= b' ')
    {
        return Err(invalid);
    }
    Url::parse(raw).map_err(|_| invalid)?;
    let (host, port) = if let Some((bracketed, rest)) = authority.split_once(']') {
        let host = bracketed.strip_prefix('[').ok_or(invalid)?;
        let port = if rest.is_empty() {
            None
        } else {
            Some(rest.strip_prefix(':').ok_or(invalid)?)
        };
        (host, port)
    } else {
        authority
            .split_once(':')
            .map_or((authority, None), |(host, port)| (host, Some(port)))
    };
    let host = host.to_lowercase();
    if host.is_empty()
        || (scheme == "http"
            && host != "localhost"
            && !host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()))
    {
        return Err(invalid);
    }
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    let port = match port.filter(|value| !value.is_empty()) {
        Some(port) => format!(":{}", port.parse::<u16>().map_err(|_| invalid)?),
        None => String::new(),
    };
    let path = path.trim_end_matches('/');
    let delimiter = if path.is_empty() { "" } else { "/" };
    Ok(format!("{scheme}://{host}{port}{delimiter}{path}"))
}

impl Config {
    fn parse(input: &[u8]) -> Result<Self> {
        let mut config: Self = serde_json::from_slice(input).map_err(|_| "invalid-config")?;
        let skills_root = config.root.join("skills");
        if config.schema != 1
            || !matches!(
                config.scope.as_str(),
                "hermes-profile" | "openclaw-profile" | "openclaw-workspace"
            )
            || (config.scope != "openclaw-workspace" && config.root != config.profile)
            || config.state_dir != config.profile.join(STATE_DIR)
            || config.state_dir.starts_with(&skills_root)
            || [&config.token_file, &config.executable]
                .iter()
                .any(|path| path.starts_with(&skills_root) || path.starts_with(&config.state_dir))
            || ![
                &config.profile,
                &config.root,
                &config.state_dir,
                &config.token_file,
                &config.executable,
            ]
            .into_iter()
            .all(|path| strict_path(path))
            || !(1..=128).contains(&config.owner.len())
            || !config
                .owner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:@-".contains(&b))
            || config.skills.len() > MAX_SKILLS
            || (config.discovery.is_none() && (config.skills.is_empty() || config.prepare))
            || config
                .discovery
                .as_ref()
                .is_some_and(|policy| !policy.valid())
            || config
                .resume
                .as_ref()
                .is_some_and(|resume| config.prepare || !resume.valid())
            || config.skills.iter().any(|(name, policy)| {
                !name_valid(name)
                    || policy.expected_revision > MAX_REVISION
                    || policy
                        .review_version
                        .as_deref()
                        .is_some_and(|version| !version_valid(version))
                    || policy.review_prefix.as_deref().is_some_and(|prefix| {
                        policy.review_version.is_some() || !review_prefix_valid(prefix)
                    })
                    || policy.path.as_deref().is_some_and(|path| {
                        !valid_relative(path, 8) || path.rsplit('/').next() != Some(name.as_str())
                    })
            })
        {
            return Err("invalid-config");
        }
        config.registry = registry_url(&config.registry)?;
        Ok(config)
    }

    fn binding(&self) -> Binding {
        Binding {
            profile: self.profile.clone(),
            scope: self.scope.clone(),
            root: self.root.clone(),
            registry: self.registry.clone(),
            owner: self.owner.clone(),
        }
    }
}

fn open_directory(path: &Path) -> rustix::io::Result<OwnedFd> {
    let mut directory = fs::open("/", DIRECTORY, Mode::empty())?;
    for part in path.components().skip(1) {
        directory = fs::openat(&directory, part.as_os_str(), DIRECTORY, Mode::empty())?;
    }
    Ok(directory)
}

fn same_stamp(before: &Stat, after: &Stat) -> bool {
    (
        before.st_dev,
        before.st_ino,
        before.st_mode,
        before.st_nlink,
        before.st_size,
    ) == (
        after.st_dev,
        after.st_ino,
        after.st_mode,
        after.st_nlink,
        after.st_size,
    ) && (
        before.st_mtime,
        before.st_mtime_nsec,
        before.st_ctime,
        before.st_ctime_nsec,
    ) == (
        after.st_mtime,
        after.st_mtime_nsec,
        after.st_ctime,
        after.st_ctime_nsec,
    )
}

fn read_snapshot(
    directory: &impl AsFd,
    name: &std::ffi::OsStr,
    limit: usize,
    private: bool,
) -> Result<Option<Vec<u8>>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match fs::openat(directory, name, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT) => return Ok(None),
        Err(_) => return Err("unsafe-file"),
    };
    let before = fs::fstat(&file).map_err(|_| "unsafe-file")?;
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile
        || before.st_nlink != 1
        || (private
            && (before.st_uid != geteuid().as_raw()
                || !matches!(before.st_mode & 0o7777, 0o400 | 0o600)))
        || before.st_size > limit as _
    {
        return Err("unsafe-file");
    }
    let mut data = Vec::new();
    (&file)
        .take((limit + 1) as u64)
        .read_to_end(&mut data)
        .map_err(|_| "unsafe-file")?;
    if data.len() > limit
        || !same_stamp(&before, &fs::fstat(&file).map_err(|_| "unstable-file")?)
        || !same_stamp(
            &before,
            &fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| "unstable-file")?,
        )
    {
        return Err("unstable-file");
    }
    Ok(Some(data))
}

fn lock_state(config: &Config) -> Result<FlockGuard<OwnedFd>> {
    let profile = open_directory(&config.profile).map_err(|_| "unsafe-state")?;
    if config.resume.is_none() {
        match fs::mkdirat(&profile, STATE_DIR, DIR_MODE) {
            Ok(()) => fs::fsync(&profile).map_err(|_| "unsafe-state")?,
            Err(Errno::EXIST) => (),
            Err(_) => return Err("unsafe-state"),
        }
    }
    let directory = fs::openat(&profile, STATE_DIR, DIRECTORY, Mode::empty()).map_err(|error| {
        if config.resume.is_some() && error == Errno::NOENT {
            "resume-not-enrolled"
        } else {
            "unsafe-state"
        }
    })?;
    let info = fs::fstat(&directory).map_err(|_| "unsafe-state")?;
    if info.st_uid != geteuid().as_raw() || info.st_mode & 0o7777 != 0o700 {
        return Err("unsafe-state");
    }
    FlockGuard::acquire(directory, FlockOperation::NonBlockingLockExclusive).map_err(|error| {
        if error == Errno::AGAIN {
            "busy"
        } else {
            "unsafe-state"
        }
    })
}

impl SkillState {
    fn empty(expected: u64) -> Self {
        Self {
            initial_revision: expected,
            revision: expected,
            digest: None,
            save: None,
            save_alternates: Vec::new(),
            reviews: BTreeMap::new(),
        }
    }

    fn candidates(&self) -> impl Iterator<Item = &SaveIntent> {
        self.save.iter().chain(&self.save_alternates)
    }

    fn generated_reviews(&self) -> usize {
        self.reviews
            .values()
            .filter(|intent| intent.review_prefix.is_some())
            .count()
    }

    fn valid(&self) -> bool {
        let mut digests = BTreeSet::new();
        self.initial_revision <= self.revision
            && self.revision <= MAX_REVISION
            && self
                .digest
                .as_deref()
                .map_or(self.revision == self.initial_revision, |digest| {
                    self.revision > 0 && digest_valid(digest)
                })
            && (self.save.is_some() || self.save_alternates.is_empty())
            && self.save_alternates.len() < MAX_SAVE_CANDIDATES
            && self.candidates().all(|intent| {
                intent.revision == self.revision + 1
                    && intent.revision <= MAX_REVISION
                    && digest_valid(&intent.digest)
                    && digests.insert(&intent.digest)
                    && intent.valid_version()
                    && intent
                        .version
                        .as_deref()
                        .is_none_or(|version| !self.reviews.contains_key(version))
            })
            && self.generated_reviews() <= MAX_GENERATED_REVIEWS
            && self.reviews.iter().all(|(version, intent)| {
                version_valid(version)
                    && (1..=self.revision).contains(&intent.revision)
                    && digest_valid(&intent.digest)
                    && intent.ticket.as_deref().is_none_or(|id| hex_string(id, 32))
                    && intent.review_prefix.as_deref().is_none_or(|prefix| {
                        intent.ticket.is_none()
                            && review_prefix_valid(prefix)
                            && *version == format!("{prefix}.{}", intent.revision)
                    })
            })
    }

    fn acknowledge(&mut self, intent: &SaveIntent) {
        self.revision = intent.revision;
        self.digest = Some(intent.digest.clone());
        self.save = None;
        self.save_alternates.clear();
        if let Some(version) = &intent.version {
            self.reviews.insert(
                version.clone(),
                ReviewIntent {
                    revision: intent.revision,
                    digest: intent.digest.clone(),
                    ticket: None,
                    review_prefix: intent.review_prefix.clone(),
                },
            );
        }
    }
}

fn load_state(directory: &impl AsFd, config: &Config) -> Result<State> {
    let binding = config.binding();
    let Some(data) = read_snapshot(directory, STATE_FILE.as_ref(), MAX_METADATA, true)? else {
        return Ok(State {
            schema: 1,
            binding,
            skills: BTreeMap::new(),
            discovery: None,
        });
    };
    let state: State = serde_json::from_slice(&data).map_err(|error| {
        if error.is_data() {
            "state-mismatch"
        } else {
            "invalid-config-or-state"
        }
    })?;
    if state.schema != state.current_schema()
        || state.binding != binding
        || state.binding.profile.as_os_str() != binding.profile.as_os_str()
        || state.binding.root.as_os_str() != binding.root.as_os_str()
        || state
            .skills
            .iter()
            .any(|(name, item)| !name_valid(name) || !item.valid())
        || state.discovery.as_ref().is_some_and(|ledger| {
            !ledger.valid(|name| {
                state
                    .skills
                    .get(name)
                    .is_some_and(|entry| entry.initial_revision == 0)
            })
        })
    {
        return Err("state-mismatch");
    }
    Ok(state)
}

fn persist(directory: &impl AsFd, state: &State) -> Result<()> {
    let data = serde_json::to_vec(state).map_err(|_| "local-check-failed")?;
    if data.len() > MAX_METADATA {
        return Err("state-limit");
    }
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(|_| "local-check-failed")?;
    let prefix = nonce.map(|byte| format!("{byte:02x}")).concat();
    let name = format!("state-{prefix}");
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd =
        fs::openat(directory, name.as_str(), flags, FILE_MODE).map_err(|_| "local-check-failed")?;
    let mut stage = File::from(fd);
    let result = (|| -> std::io::Result<()> {
        fs::fchmod(&stage, FILE_MODE)?;
        stage.write_all(&data)?;
        stage.sync_all()?;
        fs::renameat(directory, name.as_str(), directory, STATE_FILE)?;
        fs::fsync(directory)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::unlinkat(directory, name.as_str(), AtFlags::empty());
    }
    result.map_err(|_| "local-check-failed")
}

fn registry(config: &Config) -> Result<RemoteClient> {
    let file = config.token_file.file_name().ok_or("invalid-config")?;
    let parent = config.token_file.parent().ok_or("invalid-config")?;
    let directory = open_directory(parent).map_err(|_| "invalid-config-or-state")?;
    let bytes = read_snapshot(&directory, file, 4096, true)?.ok_or("invalid-config-or-state")?;
    let token = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    if token.is_empty() || !token.iter().all(|b| matches!(b, b'!'..=b'~')) {
        return Err("invalid-credential");
    }
    let token = std::str::from_utf8(token).map_err(|_| "invalid-credential")?;
    RemoteClient::with_timeout(&config.registry, Some(token), Duration::from_secs(4))
        .map_err(|_| "registry-unavailable")
}

fn require_agent(registry: &RemoteClient) -> Result<()> {
    let access = call::<Value>(registry, "tracked_access", json!({}), MAX_METADATA)?;
    if access == json!({"own": true, "operate": false, "review": false}) {
        Ok(())
    } else {
        Err("permission-denied")
    }
}

fn remote_error(error: RemoteError) -> &'static str {
    match error.code.as_str() {
        "usage_error" => "invalid-registry-request",
        "permission_denied" => "permission-denied",
        "conflict" => "conflict",
        "validation_failed" => "validation-rejected",
        _ if error.message.contains("response exceeds") => "invalid-registry-receipt",
        _ => "registry-unavailable",
    }
}

fn call<T: serde::de::DeserializeOwned>(
    registry: &RemoteClient,
    method: &str,
    payload: Value,
    limit: usize,
) -> Result<T> {
    let value = registry
        .call_with_response_limit(method, payload, limit)
        .map_err(remote_error)?;
    serde_json::from_value(value).map_err(|_| "invalid-registry-receipt")
}

enum ReviewReceipt {
    Submitted(Ticket),
    Unavailable {
        status: &'static str,
        revision: u64,
        version: String,
    },
}

impl ReviewReceipt {
    fn guard_unsupported(&self) -> bool {
        matches!(
            self,
            Self::Unavailable {
                status: "review-guard-unsupported",
                ..
            }
        )
    }

    fn progress(receipt: Option<Self>, default: &'static str, revision: u64) -> Value {
        match receipt {
            Some(Self::Submitted(ticket)) => {
                json!({"status": "submitted", "revision": ticket.revision,
                                                    "ticket": ticket.id, "review_status": ticket.status})
            }
            Some(Self::Unavailable {
                status,
                revision: review_revision,
                version,
            }) => {
                json!({"status": status, "revision": revision, "review_revision": review_revision,
                       "review_version": version})
            }
            None => json!({"status": default, "revision": revision}),
        }
    }
}

fn guarded_review_error(error: &RemoteError) -> Option<&'static str> {
    match (error.http_status, error.code.as_str()) {
        (Some(409), "conflict")
            if error.details.get("reason").and_then(Value::as_str)
                == Some("review-version-conflict") =>
        {
            Some("review-version-conflict")
        }
        (Some(400), "usage_error")
            if matches!(
                error.message.as_str(),
                "unknown parameters for tracked_submit"
                    | "unknown parameters for tracked_submit: [\"guard_version\"]"
            ) =>
        {
            Some("review-guard-unsupported")
        }
        _ => None,
    }
}

fn history(
    registry: &RemoteClient,
    owner: &str,
    name: &str,
    before: Option<u64>,
) -> Result<Vec<Revision>> {
    let rows: Vec<Revision> = call(
        registry,
        "tracked_history",
        json!({"owner": owner, "name": name, "before_revision": before}),
        MAX_HISTORY_RESPONSE,
    )?;
    let mut previous = before.unwrap_or(MAX_REVISION + 1);
    if rows.len() > 200 {
        return Err("invalid-registry-receipt");
    }
    for row in &rows {
        if row.owner != owner
            || row.name != name
            || row.revision == 0
            || row.revision >= previous
            || !digest_valid(&row.digest)
        {
            return Err("invalid-registry-receipt");
        }
        previous = row.revision;
    }
    Ok(rows)
}

fn matches_revision(row: &Revision, owner: &str, name: &str, revision: u64, digest: &str) -> bool {
    row.owner == owner
        && row.name == name
        && row.saved_by == owner
        && row.revision == revision
        && row.digest == digest
}

fn check_unmanaged(target: &Path, name: &str) -> Result<()> {
    let status = managed_install::status(target, false).map_err(|_| "local-check-failed")?;
    let installed = status["installed"].as_array().ok_or("local-check-failed")?;
    if installed
        .iter()
        .any(|item| item["name"].as_str() == Some(name))
    {
        return Err("managed-install");
    }
    Ok(())
}

fn open_source(path: &Path) -> Result<OwnedFd> {
    open_directory(path).map_err(|error| {
        if error == Errno::NOENT {
            "missing"
        } else {
            "local-check-failed"
        }
    })
}

fn check_hermes_hub(target: &Path, selected: &Path) -> Result<()> {
    let hub = match open_directory(&target.join(".hub")) {
        Ok(hub) => hub,
        Err(Errno::NOENT) => return Ok(()),
        Err(_) => return Err("local-check-failed"),
    };
    let Some(data) = read_snapshot(&hub, "lock.json".as_ref(), MAX_METADATA, false)? else {
        return Ok(());
    };
    let lock: Value = serde_json::from_slice(&data).map_err(|_| "local-check-failed")?;
    let installed = lock["installed"].as_object().ok_or("local-check-failed")?;
    for (key, item) in installed {
        if !item.is_object() {
            return Err("local-check-failed");
        }
        let includes = item["install_path"]
            .as_str()
            .filter(|path| !path.is_empty())
            .is_some_and(|path| {
                !Path::new(path)
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
                    && selected.starts_with(target.join(path))
            });
        if selected
            .file_name()
            .is_some_and(|name| name == key.as_str())
            || includes
        {
            return Err("managed-install");
        }
    }
    Ok(())
}

fn check_source(target: &Path, relative: &str, hermes: bool) -> Result<PathBuf> {
    if hermes {
        check_hermes_hub(target, &target.join(relative))?;
    }
    let mut path = target.to_path_buf();
    for name in relative.split('/') {
        check_unmanaged(&path, name)?;
        path.push(name);
        let directory = open_source(&path)?;
        match fs::statat(&directory, ".clawhub", AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Err("managed-install"),
            Err(Errno::NOENT) => (),
            Err(_) => return Err("local-check-failed"),
        }
    }
    Ok(path)
}

fn capture(path: &Path) -> Result<package::Tree> {
    let tree = package_tree::read_sync_tree_at(open_source(path)?).map_err(|error| {
        if error.to_string().contains("changed while reading") {
            "unstable-file"
        } else {
            "invalid-skill"
        }
    })?;
    if !tree.contains_key("SKILL.md") {
        return Err("invalid-skill");
    }
    Ok(tree)
}

fn validate_snapshot(tree: &package::Tree, name: &str) -> Result<()> {
    if validation::validate(
        tree.iter().map(|(path, file)| (path.as_str(), file)),
        Some(name),
    )
    .ok
    {
        Ok(())
    } else {
        Err("invalid-skill")
    }
}

struct Sync<'a> {
    config: &'a Config,
    registry: RemoteClient,
    state: State,
    state_dir: &'a OwnedFd,
    journal_error: Option<&'static str>,
}

impl Sync<'_> {
    fn save_state(&mut self) -> Result<()> {
        self.state.schema = self.state.current_schema();
        let result = persist(self.state_dir, &self.state);
        self.journal_error = result.err();
        result
    }

    fn reconcile_review(&mut self, name: &str, policy: &Policy) -> Result<Option<ReviewReceipt>> {
        let reviews = &self.state.skills[name].reviews;
        let pending = match policy.review_prefix.as_deref() {
            Some(prefix) => reviews
                .iter()
                .filter(|(_, intent)| intent.review_prefix.as_deref() == Some(prefix))
                .min_by_key(|(_, intent)| intent.revision),
            None => policy
                .review_version
                .as_deref()
                .and_then(|version| reviews.get_key_value(version))
                .filter(|(_, intent)| intent.review_prefix.is_none()),
        };
        let Some((version, intent)) = pending.filter(|(_, intent)| intent.ticket.is_none()) else {
            return Ok(None);
        };
        let owner = &self.config.owner;
        let rows = history(&self.registry, owner, name, Some(intent.revision + 1))?;
        if !rows
            .first()
            .is_some_and(|row| matches_revision(row, owner, name, intent.revision, &intent.digest))
        {
            return Err("invalid-registry-receipt");
        }
        let response = self.registry.call_with_response_limit(
            "tracked_submit",
            json!({"owner": owner, "name": name, "revision": intent.revision, "version": version, "guard_version": true}),
            MAX_METADATA,
        );
        let ticket: Ticket = match response {
            Ok(value) => serde_json::from_value(value).map_err(|_| "invalid-registry-receipt")?,
            Err(error) => {
                let status = guarded_review_error(&error).ok_or_else(|| remote_error(error))?;
                let revision = intent.revision;
                let version = version.clone();
                if status == "review-version-conflict" {
                    // The transaction checked the exact tuple first, so this
                    // conflicting intent cannot produce a review ticket.
                    self.state
                        .skills
                        .get_mut(name)
                        .unwrap()
                        .reviews
                        .remove(&version);
                    self.save_state()?;
                }
                return Ok(Some(ReviewReceipt::Unavailable {
                    status,
                    revision,
                    version,
                }));
            }
        };
        if ticket.owner != *owner
            || ticket.name != name
            || ticket.revision != intent.revision
            || ticket.digest != intent.digest
            || ticket.version != *version
            || ticket.submitted_by != *owner
            || ticket.submitted_kind != "agent"
            || !hex_string(&ticket.id, 32)
            || !matches!(ticket.status.as_str(), "pending" | "reviewed" | "rejected")
        {
            return Err("invalid-registry-receipt");
        }
        let reviews = &mut self.state.skills.get_mut(name).unwrap().reviews;
        // A generated version belongs to this immutable revision. Keep only
        // outstanding intents, since the registry can read the confirmed ticket.
        if policy.review_prefix.is_some() {
            reviews.remove(&ticket.version);
        } else {
            reviews.get_mut(&ticket.version).unwrap().ticket = Some(ticket.id.clone());
        }
        self.save_state()?;
        Ok(Some(ReviewReceipt::Submitted(ticket)))
    }

    fn reconcile(&mut self, name: &str, policy: &Policy, scoped: bool) -> Result<Value> {
        let entry = self
            .state
            .skills
            .entry(name.into())
            .or_insert_with(|| SkillState::empty(policy.expected_revision));
        if policy.expected_revision != entry.initial_revision {
            return Err("baseline-changed");
        }
        let mut reviewed = self.reconcile_review(name, policy)?;
        if matches!(reviewed, Some(ReviewReceipt::Submitted(_))) {
            return Ok(ReviewReceipt::progress(reviewed, "submitted", 0));
        }
        let owner = &self.config.owner;
        let rows = history(&self.registry, owner, name, None)?;
        let latest = rows.first();
        let head = latest.map_or(0, |row| row.revision);
        let entry = &self.state.skills[name];
        if let Some(revision) = entry
            .save
            .as_ref()
            .map(|pending| pending.revision)
            .filter(|revision| head >= *revision)
        {
            let older;
            let row = if let Some(row) = rows.iter().find(|row| row.revision == revision) {
                Some(row)
            } else {
                older = history(&self.registry, owner, name, Some(revision + 1))?;
                older.first()
            };
            let winner = entry
                .candidates()
                .find(|intent| {
                    row.is_some_and(|row| {
                        matches_revision(row, owner, name, revision, &intent.digest)
                    })
                })
                .cloned()
                .ok_or("remote-drift")?;
            self.state
                .skills
                .get_mut(name)
                .unwrap()
                .acknowledge(&winner);
            self.save_state()?;
            if reviewed.is_none() {
                reviewed = self.reconcile_review(name, policy)?;
            }
            if matches!(reviewed, Some(ReviewReceipt::Submitted(_))) {
                return Ok(ReviewReceipt::progress(reviewed, "submitted", head));
            }
        }
        let entry = &self.state.skills[name];
        if head != entry.revision
            || latest
                .zip(entry.digest.as_deref())
                .is_some_and(|(row, digest)| row.digest != digest)
        {
            return Err("remote-drift");
        }
        let skills_root = self.config.root.join("skills");
        let relative = policy.path.as_deref().unwrap_or(name);
        let hermes = self.config.scope == "hermes-profile";
        let path = check_source(&skills_root, relative, hermes)?;
        let tree = capture(&path)?;
        let digest = package::tree_digest(&tree);
        if latest.is_some_and(|row| row.digest == digest) {
            if entry.digest.is_none() {
                self.state.skills.get_mut(name).unwrap().digest = Some(digest);
                self.save_state()?;
            }
            return Ok(ReviewReceipt::progress(reviewed, "unchanged", head));
        }
        if head == MAX_REVISION {
            return Err("revision-limit");
        }
        let retained = entry
            .candidates()
            .find(|intent| intent.digest == digest)
            .cloned();
        if retained.is_none() && entry.candidates().count() >= MAX_SAVE_CANDIDATES {
            return Err("save-candidates-limit");
        }
        validate_snapshot(&tree, name)?;
        let archive = package::pack(&tree).map_err(|_| "invalid-skill")?;
        check_source(&skills_root, relative, hermes)?;
        if scoped {
            discovery::verify(
                &self.config.root,
                self.config.discovery.as_ref(),
                self.state.discovery.as_ref().unwrap(),
            )?;
        }
        let intent = match retained {
            Some(intent) => intent,
            None => {
                let revision = head + 1;
                let mut review_prefix = None;
                let version = match &policy.review_prefix {
                    Some(prefix) => {
                        let version = format!("{prefix}.{revision}");
                        if entry.reviews.contains_key(&version) {
                            // The earlier intent keeps the version even if its
                            // response is unknown. Save the new bytes privately.
                            if reviewed.is_none() {
                                reviewed = Some(ReviewReceipt::Unavailable {
                                    status: "review-version-conflict",
                                    revision,
                                    version,
                                });
                            }
                            None
                        } else {
                            if entry.generated_reviews() >= MAX_GENERATED_REVIEWS {
                                if reviewed
                                    .as_ref()
                                    .is_some_and(ReviewReceipt::guard_unsupported)
                                {
                                    return Ok(ReviewReceipt::progress(
                                        reviewed,
                                        "unchanged",
                                        head,
                                    ));
                                }
                                return Err("review-candidates-limit");
                            }
                            review_prefix = Some(prefix.clone());
                            Some(version)
                        }
                    }
                    None => policy
                        .review_version
                        .clone()
                        .filter(|version| !entry.reviews.contains_key(version)),
                };
                let intent = SaveIntent {
                    revision,
                    digest,
                    version,
                    review_prefix,
                };
                let entry = self.state.skills.get_mut(name).unwrap();
                // An unchanged remote head does not rule out a previous request still in flight.
                if entry.save.is_some() {
                    entry.save_alternates.push(intent.clone());
                } else {
                    entry.save = Some(intent.clone());
                }
                if scoped {
                    self.state.discovery.as_mut().unwrap().enroll(name);
                }
                self.save_state()?;
                intent
            }
        };
        let row: Revision = call(
            &self.registry,
            "tracked_save",
            json!({"owner": owner, "expected_revision": head, "package_b64": STANDARD.encode(archive)}),
            MAX_METADATA,
        )?;
        if !matches_revision(&row, owner, name, intent.revision, &intent.digest) {
            return Err("invalid-registry-receipt");
        }
        self.state
            .skills
            .get_mut(name)
            .unwrap()
            .acknowledge(&intent);
        self.save_state()?;
        if reviewed.is_none() {
            reviewed = self.reconcile_review(name, policy)?;
        }
        Ok(ReviewReceipt::progress(reviewed, "saved", intent.revision))
    }
}

pub fn run(input: impl Read) -> Result<Value> {
    let mut source = Vec::new();
    input
        .take((MAX_METADATA + 1) as u64)
        .read_to_end(&mut source)
        .map_err(|_| "invalid-config")?;
    if source.len() > MAX_METADATA {
        return Err("invalid-config");
    }
    let config = Config::parse(&source)?;
    let directory = match lock_state(&config) {
        Err("busy") => return Ok(json!({"status": "busy"})),
        other => other?,
    };
    let mut state = load_state(&*directory, &config)?;
    if let Some(request) = &config.resume {
        return resume::run(&config, &mut state, &*directory, request);
    }
    let mut output = json!({});
    let mut discovered = BTreeSet::new();
    if let Some(policy) = &config.discovery {
        match discovery::scan(
            &config.root,
            policy,
            state.discovery.as_ref(),
            config.prepare,
        ) {
            Ok((baseline, names)) => {
                if let Some(baseline) = baseline {
                    state.discovery = Some(baseline);
                    state.schema = state.current_schema();
                    persist(&*directory, &state)?;
                }
                let ledger = state.discovery.as_ref().unwrap();
                output["discovery"] = json!({"status": "ready", "directory": ledger.directory,
                    "preexisting": ledger.baseline.len(), "enrolled": ledger.enrolled.len()});
                if !config.prepare {
                    discovered.extend(ledger.enrolled.iter().cloned());
                    discovered.extend(names.into_iter().filter(|name| {
                        ledger.baseline.binary_search(name).is_err()
                            && !state.skills.contains_key(name)
                    }));
                    discovered.retain(|name| !config.skills.contains_key(name));
                }
            }
            Err(status) => output["discovery"] = json!({"status": status}),
        }
    }
    if config.prepare {
        return Ok(output);
    }
    let mut policies = config.skills.clone();
    let mut occupied: BTreeSet<_> = config.skills.keys().cloned().collect();
    if let Some(ledger) = &state.discovery {
        occupied.extend(ledger.enrolled.iter().cloned());
        if !discovered.is_empty() && occupied.len() > MAX_SKILLS {
            output["discovery"]["status"] = json!("discovery-skill-limit");
        } else if let Some(policy) = &config.discovery {
            for name in discovered {
                let path = ledger.enrollment_path(&name);
                policies.insert(
                    name,
                    Policy {
                        expected_revision: 0,
                        review_version: None,
                        review_prefix: policy.review_prefix.clone(),
                        path: Some(path),
                    },
                );
            }
        }
    }
    let registry = registry(&config)?;
    let access = require_agent(&registry);
    let mut sync = Sync {
        config: &config,
        registry,
        state,
        state_dir: &directory,
        journal_error: None,
    };
    let mut outcomes = BTreeMap::new();
    for (name, policy) in &policies {
        if let Err(status) = access {
            outcomes.insert(name, json!({"status": status}));
            continue;
        }
        let explicit = config.skills.contains_key(name);
        let ledger = sync.state.discovery.as_ref();
        let was_enrolled = ledger.is_some_and(|ledger| ledger.enrolled(name));
        let scoped = !explicit || was_enrolled;
        if scoped && ledger.unwrap().enrollment_path(name) != policy.path.as_deref().unwrap_or(name)
        {
            outcomes.insert(name, json!({"status": "discovery-path-mismatch"}));
            continue;
        }
        if !explicit && !was_enrolled && occupied.len() >= MAX_SKILLS {
            output["discovery"]["status"] = json!("discovery-skill-limit");
            continue;
        }
        let existed = sync.state.skills.contains_key(name);
        let scope_check = if scoped {
            discovery::verify(&config.root, config.discovery.as_ref(), ledger.unwrap())
        } else {
            Ok(())
        };
        let receipt = scope_check.and_then(|()| sync.reconcile(name, policy, scoped));
        if let Some(error) = sync.journal_error {
            return Err(error);
        }
        if !existed
            && sync
                .state
                .skills
                .get(name)
                .is_some_and(|entry| entry.save.is_none() && entry.digest.is_none())
        {
            // A tentative name counts only once an exact intent is durable.
            sync.state.skills.remove(name);
        }
        if !explicit
            && !was_enrolled
            && sync
                .state
                .discovery
                .as_ref()
                .is_some_and(|ledger| ledger.enrolled(name))
        {
            occupied.insert(name.clone());
            output["discovery"]["enrolled"] =
                json!(sync.state.discovery.as_ref().unwrap().enrolled.len());
        }
        outcomes.insert(
            name,
            receipt.unwrap_or_else(|status| json!({"status": status})),
        );
    }
    output["skills"] = json!(outcomes);
    Ok(output)
}
