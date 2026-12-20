//! One-shot, owner-scoped initial private backup of one approved Hermes profile.

mod authority;
mod source;

use crate::package;
use regex::bytes::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    io::Read,
    path::Path,
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};

const MAX_WIRE: usize = 64 * 1024;
const MAX_SELECTION: usize = 32;
const CONNECTOR_TIME: Duration = Duration::from_secs(45);

#[derive(Clone, Copy, Debug)]
pub enum Failure {
    InvalidRequest,
    UnsafeSource,
    InventoryLimit,
    UnsafeCredential,
    RegistryUnavailable,
    RegistryIdentityMismatch,
    PermissionDenied,
    ScopeChanged,
}

impl Failure {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::UnsafeSource => "unsafe_source",
            Self::InventoryLimit => "inventory_limit",
            Self::UnsafeCredential => "unsafe_credential",
            Self::RegistryUnavailable => "registry_unavailable",
            Self::RegistryIdentityMismatch => "registry_identity_mismatch",
            Self::PermissionDenied => "permission_denied",
            Self::ScopeChanged => "scope_changed",
        }
    }
}

type Result<T> = std::result::Result<T, Failure>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    schema: u32,
    operation: Operation,
    profile: String,
    registry: String,
    store_id: String,
    owner: String,
    credential: Credential,
    #[serde(default, deserialize_with = "present")]
    scope_revision: Option<String>,
    #[serde(default, deserialize_with = "present")]
    selection: Option<Vec<Selection>>,
}

fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(input).map(Some)
}

#[derive(Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Preview,
    Confirm,
    Readback,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credential {
    kind: CredentialKind,
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum CredentialKind {
    File,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    candidate_id: String,
    name: String,
    digest: String,
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Eligible,
    InvalidSkill,
    UnsupportedEntry,
    DuplicateName,
    AlreadyBackedUp,
    Conflict,
    Unconfirmed,
    Saved,
    Confirmed,
    SourceChanged,
}

#[derive(Serialize, Clone, Copy)]
struct Observation {
    status: Status,
    initial_revision: Option<u64>,
    head_revision: Option<u64>,
}

impl Observation {
    fn new(status: Status) -> Self {
        Self {
            status,
            initial_revision: None,
            head_revision: None,
        }
    }
}

#[derive(Serialize)]
struct Reply<T> {
    schema: u8,
    status: &'static str,
    scope_revision: String,
    items: Vec<T>,
}

#[derive(Serialize)]
struct PreviewItem {
    candidate_id: String,
    name: Option<String>,
    relative_path: Option<String>,
    digest: Option<String>,
    file_count: Option<usize>,
    total_bytes: Option<usize>,
    #[serde(flatten)]
    observation: Observation,
}

#[derive(Serialize)]
struct Receipt<'a> {
    candidate_id: &'a str,
    name: &'a str,
    digest: &'a str,
    #[serde(flatten)]
    observation: Observation,
}

fn is_hex(input: &str, length: usize) -> bool {
    input.len() == length
        && input
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn valid_name(input: &str) -> bool {
    input.len() <= crate::validation::MAX_NAME
        && input.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn physical_path(path: &str) -> bool {
    path.len() <= 4096
        && path.strip_prefix('/').is_some_and(|end| {
            end.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && !part.bytes().any(|byte| byte < b' ' || byte == 127)
            })
        })
}

impl Request {
    fn parse(input: impl Read) -> Result<Self> {
        let mut data = Vec::new();
        input
            .take((MAX_WIRE + 1) as u64)
            .read_to_end(&mut data)
            .map_err(|_| Failure::InvalidRequest)?;
        if data.len() > MAX_WIRE {
            return Err(Failure::InvalidRequest);
        }
        let mut request: Self =
            serde_json::from_slice(&data).map_err(|_| Failure::InvalidRequest)?;
        if request.schema != 1
            || !physical_path(&request.profile)
            || !request
                .store_id
                .strip_prefix("store-")
                .is_some_and(|id| is_hex(id, 12))
            || request.owner.is_empty()
            || request.owner.len() > 128
            || !request
                .owner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:@-".contains(&b))
        {
            return Err(Failure::InvalidRequest);
        }
        if !physical_path(&request.credential.path) {
            return Err(Failure::InvalidRequest);
        }
        if Path::new(&request.credential.path).starts_with(&request.profile) {
            return Err(Failure::UnsafeCredential);
        }
        request.registry =
            authority::canonical_base(&request.registry).ok_or(Failure::InvalidRequest)?;
        match (
            request.operation,
            &request.scope_revision,
            &request.selection,
        ) {
            (Operation::Preview, None, None) => (),
            (Operation::Confirm | Operation::Readback, Some(scope), Some(selection))
                if is_hex(scope, 64) =>
            {
                let mut ids = BTreeSet::new();
                let mut names = BTreeSet::new();
                if selection.is_empty()
                    || selection.len() > MAX_SELECTION
                    || !selection.iter().all(|item| {
                        is_hex(&item.candidate_id, 64)
                            && valid_name(&item.name)
                            && package::canonical_digest(&item.digest)
                            && ids.insert(&item.candidate_id)
                            && names.insert(&item.name)
                    })
                {
                    return Err(Failure::InvalidRequest);
                }
            }
            _ => return Err(Failure::InvalidRequest),
        }
        Ok(request)
    }
}

fn framed_hash(domain: &str, fields: &[&str]) -> String {
    let mut result = Sha256::new();
    result.update(domain);
    result.update([0]);
    for field in fields {
        result.update((field.len() as u32).to_be_bytes());
        result.update(field.as_bytes());
    }
    format!("{:x}", result.finalize())
}

fn encode(reply: &impl Serialize, secret: &Regex) -> Result<String> {
    let data = serde_json::to_string(reply).map_err(|_| Failure::InventoryLimit)?;
    if data.len() >= MAX_WIRE {
        return Err(Failure::InventoryLimit);
    }
    if secret.is_match(data.as_bytes()) {
        return Err(Failure::UnsafeCredential);
    }
    Ok(data)
}

/// Own the connector deadline, including stdin, physical source I/O and
/// readback. Restore the last sanitized progress receipt if the deadline
/// expires after confirmation was admitted.
pub fn run() -> Result<String> {
    let deadline = Instant::now() + CONNECTOR_TIME;
    let progress = Arc::new(Mutex::new(None));
    let worker_progress = Arc::clone(&progress);
    let (reply, outcome) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .spawn(move || {
            let result = execute(std::io::stdin().lock(), deadline, &worker_progress);
            let _ = reply.send(result);
        })
        .map_err(|_| Failure::RegistryUnavailable)?;
    match outcome.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => progress
            .try_lock()
            .ok()
            .and_then(|mut reply| reply.take())
            .ok_or(Failure::RegistryUnavailable),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(Failure::RegistryUnavailable),
    }
}

fn publish_progress(
    reply: &Reply<Receipt<'_>>,
    secret: &Regex,
    progress: &Mutex<Option<String>>,
) -> Result<()> {
    let json = encode(reply, secret)?;
    *progress.lock().map_err(|_| Failure::RegistryUnavailable)? = Some(json);
    Ok(())
}

fn execute(
    input: impl Read,
    deadline: Instant,
    progress: &Mutex<Option<String>>,
) -> Result<String> {
    let request = Request::parse(input)?;
    let token = authority::read_credential(&request.credential)?;
    let secret = Regex::new(&regex::escape(&token)).map_err(|_| Failure::UnsafeCredential)?;
    for value in [
        &request.profile,
        &request.registry,
        &request.store_id,
        &request.owner,
        &request.credential.path,
    ] {
        if secret.is_match(value.as_bytes()) {
            return Err(Failure::UnsafeCredential);
        }
    }
    if authority::prefix_exposes_token(&request.registry, &secret) {
        return Err(Failure::UnsafeCredential);
    }
    if request.selection.as_ref().is_some_and(|selection| {
        selection.iter().any(|item| {
            [&item.candidate_id, &item.name, &item.digest]
                .iter()
                .any(|field| secret.is_match(field.as_bytes()))
        })
    }) {
        return Err(Failure::UnsafeCredential);
    }
    let authority = authority::Authority::open(&request, &token, deadline)?;
    let heads = if request.operation == Operation::Preview {
        authority.refresh_identity()?;
        Some(authority.preview_heads()?)
    } else {
        authority.authenticate()?;
        None
    };
    if request.operation == Operation::Readback {
        let scope = request.scope_revision.as_ref().unwrap().clone();
        let mut reply = effects(&request, scope);
        publish_progress(&reply, &secret, progress)?;
        for index in 0..reply.items.len() {
            if Instant::now() >= deadline {
                break;
            }
            let receipt = &mut reply.items[index];
            receipt.observation = authority.observe(
                receipt.name,
                receipt.digest,
                Status::Confirmed,
                Status::Unconfirmed,
                None,
            );
            publish_progress(&reply, &secret, progress)?;
        }
        return encode(&reply, &secret);
    }

    let source = source::Source::open(&request.profile)?;
    let scope = source.scope(&request);
    if request
        .scope_revision
        .as_ref()
        .is_some_and(|expected| *expected != scope)
    {
        return Err(Failure::ScopeChanged);
    }
    let keep: BTreeSet<&str> = request
        .selection
        .iter()
        .flatten()
        .map(|item| item.candidate_id.as_str())
        .collect();
    let mut candidates = source.scan(&scope, &secret, deadline, &keep)?;
    source.verify(&request.profile)?;
    if let Some(heads) = heads {
        let mut items = Vec::with_capacity(candidates.len());
        for candidate in candidates.into_values() {
            let mut item = candidate.item;
            if let (Status::Eligible, Some(name), Some(digest)) =
                (item.observation.status, &item.name, &item.digest)
            {
                item.observation = authority.preview(&heads, name, digest);
            }
            items.push(item);
        }
        let reply = Reply {
            schema: 1,
            status: if items.is_empty() { "empty" } else { "ready" },
            scope_revision: scope,
            items,
        };
        source.verify(&request.profile)?;
        return encode(&reply, &secret);
    }

    let mut reply = effects(&request, scope);
    // Size and secrecy must be established before any CAS request. The maximal
    // possible receipt uses fixed status names and two 20-digit integers.
    for item in &mut reply.items {
        item.observation = Observation {
            status: Status::AlreadyBackedUp,
            initial_revision: Some(u64::MAX),
            head_revision: Some(u64::MAX),
        };
    }
    encode(&reply, &secret)?;
    for item in &mut reply.items {
        item.observation = Observation::new(Status::Unconfirmed);
    }
    publish_progress(&reply, &secret, progress)?;
    let mut allow_save = true;
    let mut attempted_save = false;
    for index in 0..reply.items.len() {
        if !allow_save || Instant::now() >= deadline {
            break;
        }
        let receipt = &mut reply.items[index];
        let Some(candidate) = candidates
            .values_mut()
            .find(|candidate| candidate.item.candidate_id == receipt.candidate_id)
        else {
            receipt.observation.status = Status::SourceChanged;
            publish_progress(&reply, &secret, progress)?;
            continue;
        };
        let item = &candidate.item;
        let status = match item.observation.status {
            Status::DuplicateName => Status::DuplicateName,
            Status::InvalidSkill => Status::InvalidSkill,
            _ if item.name.as_deref() != Some(receipt.name)
                || item.digest.as_deref() != Some(receipt.digest) =>
            {
                Status::SourceChanged
            }
            _ => Status::Eligible,
        };
        if status != Status::Eligible {
            receipt.observation.status = status;
            publish_progress(&reply, &secret, progress)?;
            continue;
        }
        receipt.observation = authority.observe(
            receipt.name,
            receipt.digest,
            Status::AlreadyBackedUp,
            Status::Eligible,
            candidate.tree.as_ref(),
        );
        if receipt.observation.status != Status::Eligible {
            publish_progress(&reply, &secret, progress)?;
            continue;
        }
        receipt.observation.status = Status::Unconfirmed;
        let Some(tree) = candidate.tree.take() else {
            continue;
        };
        let Ok(package) = package::pack(&tree) else {
            continue;
        };
        if let Err(error) = authority.refresh_identity() {
            if !attempted_save {
                if matches!(
                    error,
                    Failure::RegistryIdentityMismatch | Failure::PermissionDenied
                ) {
                    return Err(error);
                }
            }
            allow_save = false;
            continue;
        }
        if source.verify(&request.profile).is_err() {
            if !attempted_save {
                return Err(Failure::ScopeChanged);
            }
            allow_save = false;
            continue;
        }
        if !candidate.still_bound(&source, &request.profile) {
            if source.verify(&request.profile).is_err() {
                if !attempted_save {
                    return Err(Failure::ScopeChanged);
                }
                allow_save = false;
                continue;
            }
            receipt.observation = Observation::new(Status::SourceChanged);
            publish_progress(&reply, &secret, progress)?;
            continue;
        }
        attempted_save = true;
        let delivery = authority.save(receipt.name, receipt.digest, &package);
        if authority.refresh_identity().is_err() {
            allow_save = false;
            continue;
        }
        let present = match delivery {
            authority::Delivery::Known => Status::Saved,
            authority::Delivery::Uncertain => Status::Confirmed,
            authority::Delivery::Invalid => Status::Unconfirmed,
        };
        receipt.observation = authority.observe(
            receipt.name,
            receipt.digest,
            present,
            Status::Unconfirmed,
            Some(&tree),
        );
        publish_progress(&reply, &secret, progress)?;
    }
    encode(&reply, &secret)
}

fn effects(request: &Request, scope_revision: String) -> Reply<Receipt<'_>> {
    let items = request
        .selection
        .as_ref()
        .unwrap()
        .iter()
        .map(|item| Receipt {
            candidate_id: &item.candidate_id,
            name: &item.name,
            digest: &item.digest,
            observation: Observation::new(Status::Unconfirmed),
        })
        .collect();
    Reply {
        schema: 1,
        status: "complete",
        scope_revision,
        items,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strict_request_separates_preview_confirm_and_readback() {
        let mut request = json!({"schema": 1, "operation": "preview", "profile": "/fixture/profile",
            "registry": "http://127.0.0.1:8765/store/", "store_id": "store-1234567890ab",
            "owner": "fixture-agent", "credential": {"kind": "file", "path": "/fixture/token"}});
        let parse = |value: &serde_json::Value| {
            Request::parse(serde_json::to_vec(value).unwrap().as_slice())
        };
        assert_eq!(
            parse(&request).unwrap().registry,
            "http://127.0.0.1:8765/store"
        );
        request["selection"] = json!(null);
        assert!(matches!(parse(&request), Err(Failure::InvalidRequest)));
        request["operation"] = json!("readback");
        request["scope_revision"] = json!("0".repeat(64));
        request["selection"] = json!([{"candidate_id": "1".repeat(64), "name": "fixture",
            "digest": format!("sha256:{}", "a".repeat(64))}]);
        assert!(parse(&request).is_ok());
        request["credential"]["path"] = json!("/fixture/profile/token");
        assert!(matches!(parse(&request), Err(Failure::UnsafeCredential)));
    }

    #[test]
    fn canonical_registry_keeps_prefixes_and_rejects_ambiguous_routes() {
        for (input, expected) in [
            (
                "https://fixture.example:443/prefix/%41/",
                "https://fixture.example:443/prefix/%41",
            ),
            ("http://[::1]:8765/private", "http://[::1]:8765/private"),
            ("http://127.0.0.9:8765/", "http://127.0.0.9:8765"),
        ] {
            assert_eq!(authority::canonical_base(input).as_deref(), Some(expected));
        }
        for input in [
            "http://localhost:8765",
            "http://127.1",
            "https://alice@fixture.example",
            "https://fixture.example/a//b",
            "https://fixture.example/a/%2e%2e",
            "https://fixture.example/a/%2f",
            "https://fixture.example/a/%x0",
            "https://fixture.example:0443",
            "HTTPS://fixture.example",
        ] {
            assert!(authority::canonical_base(input).is_none(), "{input}");
        }
    }

    #[test]
    fn framed_hash_uses_utf8_byte_lengths_and_separates_fields() {
        assert_eq!(
            framed_hash("test-frame", &["a", "é"]),
            "b6c3b5baa325b0fbf4a0445ded69b49921f27ecac32b90faf2adddbed5c381ca"
        );
        assert_ne!(
            framed_hash("test-frame", &["ab", "c"]),
            framed_hash("test-frame", &["a", "bc"])
        );
    }
}
