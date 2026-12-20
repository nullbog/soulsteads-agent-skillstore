//! Existing authenticated registry operations with bounded independent readback.

use super::{
    source::{physical_directory, same_stamp, REGULAR_FILE},
    Credential, CredentialKind, Failure, Observation, Request, Result, Status,
};
use crate::{
    package,
    remote_client::{self, RemoteClient, RemoteError},
    validation,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::Url;
use rustix::{
    fs::{self, AtFlags, FileType, Mode},
    process::geteuid,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io::Read,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::Path,
    time::{Duration, Instant},
};

const MAX_TOKEN: usize = 4096;
// A full page can contain 200 maximum-length descriptions. Allow the
// portable server's ASCII JSON escaping for supplementary Unicode too.
const MAX_METADATA: usize = 3 * 1024 * 1024;
const MAX_PACKAGE_REPLY: usize = 40 * 1024 * 1024;
const MAX_HISTORY: usize = 200;
const MAX_REVISION: u64 = (1 << 53) - 1;
const OWNER_PROBE: &str = "skillstore-bootstrap-owner-probe";
const RPC_TIME: Duration = Duration::from_secs(3);

fn decoded_segment(data: &str) -> Option<Vec<u8>> {
    let mut bytes = data.bytes();
    let mut decoded = Vec::new();
    while let Some(byte) = bytes.next() {
        if !(byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@%".contains(&byte)) {
            return None;
        }
        let value = if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            ((high << 4) + low) as u8
        } else {
            byte
        };
        if value < b' ' || value == 127 || matches!(value, b'/' | b'\\') {
            return None;
        }
        decoded.push(value);
    }
    (!matches!(decoded.as_slice(), b"." | b"..")).then_some(decoded)
}

pub(super) fn prefix_exposes_token(base: &str, secret: &regex::bytes::Regex) -> bool {
    base.split_once("://")
        .and_then(|(_, remainder)| remainder.split_once('/'))
        .is_some_and(|(_, path)| {
            path.split('/')
                .any(|segment| decoded_segment(segment).is_some_and(|raw| secret.is_match(&raw)))
        })
}

pub(super) fn canonical_base(raw: &str) -> Option<String> {
    if raw.len() > 2048
        || raw.contains(['?', '#', '\\'])
        || raw.bytes().any(|b| !(b'!'..=b'~').contains(&b))
    {
        return None;
    }
    let (scheme, rest) = raw.split_once("://")?;
    if !matches!(scheme, "https" | "http") {
        return None;
    }
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    if path.starts_with('/') || path.contains("//") {
        return None;
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    if !path.is_empty()
        && !path
            .split('/')
            .all(|segment| decoded_segment(segment).is_some())
    {
        return None;
    }
    let (host, port) = if let Some(open) = authority.strip_prefix('[') {
        let (ip, suffix) = open.split_once(']')?;
        let address = ip.parse::<Ipv6Addr>().ok()?;
        let url_host = format!("[{ip}]");
        if Url::parse(&format!("https://{url_host}/"))
            .ok()?
            .host_str()?
            != url_host
        {
            return None;
        }
        if scheme == "http" && !address.is_loopback() {
            return None;
        }
        (
            &authority[..ip.len() + 2],
            if suffix.is_empty() {
                None
            } else {
                Some(suffix.strip_prefix(':')?)
            },
        )
    } else {
        let (host, port) = authority
            .split_once(':')
            .map_or((authority, None), |(host, port)| (host, Some(port)));
        if let Ok(address) = host.parse::<Ipv4Addr>() {
            if address.to_string() != host
                || (scheme == "http" && !IpAddr::V4(address).is_loopback())
            {
                return None;
            }
        } else if scheme == "http"
            || host.len() > 253
            || !host.split('.').all(|part| {
                !part.is_empty()
                    && part.len() <= 63
                    && !part.starts_with('-')
                    && !part.ends_with('-')
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            })
        {
            return None;
        }
        (host, port)
    };
    if let Some(port) = port {
        let number = port.parse::<u16>().ok()?;
        if number == 0 || number.to_string() != port {
            return None;
        }
    }
    let base = if path.is_empty() {
        format!("{scheme}://{authority}")
    } else {
        format!("{scheme}://{authority}/{path}")
    };
    let url = Url::parse(&base).ok()?;
    if url.host_str()? != host || (url.path() != "/" && url.path().strip_prefix('/')? != path) {
        return None;
    }
    Some(base)
}

pub(super) fn read_credential(credential: &Credential) -> Result<String> {
    let CredentialKind::File = credential.kind;
    let bad = Failure::UnsafeCredential;
    let path = Path::new(&credential.path);
    let parent = physical_directory(path.parent().ok_or(bad)?).map_err(|_| bad)?;
    let name = path.file_name().ok_or(bad)?;
    let initial = fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| bad)?;
    if FileType::from_raw_mode(initial.st_mode) != FileType::RegularFile
        || initial.st_nlink != 1
        || initial.st_uid != geteuid().as_raw()
        || !matches!(initial.st_mode & 0o7777, 0o400 | 0o600)
        || initial.st_size <= 0
        || initial.st_size as usize > MAX_TOKEN
    {
        return Err(bad);
    }
    let fd = fs::openat(&parent, name, REGULAR_FILE, Mode::empty()).map_err(|_| bad)?;
    if !same_stamp(&initial, &fs::fstat(&fd).map_err(|_| bad)?) {
        return Err(bad);
    }
    let input = std::fs::File::from(fd);
    let mut data = Vec::new();
    (&input)
        .take((MAX_TOKEN + 1) as u64)
        .read_to_end(&mut data)
        .map_err(|_| bad)?;
    if data.len() != initial.st_size as usize
        || !same_stamp(&initial, &fs::fstat(&input).map_err(|_| bad)?)
        || !same_stamp(
            &initial,
            &fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| bad)?,
        )
    {
        return Err(bad);
    }
    if data.last() == Some(&b'\n') {
        data.pop();
    }
    if data.is_empty() || !data.iter().all(|byte| matches!(byte, b'!'..=b'~')) {
        return Err(bad);
    }
    String::from_utf8(data).map_err(|_| bad)
}

#[derive(Deserialize)]
struct Revision {
    owner: String,
    name: String,
    revision: u64,
    digest: String,
    saved_by: Option<String>,
}

pub(super) struct Heads(BTreeMap<String, Revision>);

pub(super) enum Delivery {
    Known,
    Uncertain,
    Invalid,
}

pub(super) struct Authority<'a> {
    request: &'a Request,
    client: RemoteClient,
    deadline: Instant,
}

impl<'a> Authority<'a> {
    pub(super) fn open(request: &'a Request, token: &str, deadline: Instant) -> Result<Self> {
        let client = RemoteClient::without_retries(&request.registry, token, RPC_TIME)
            .map_err(|_| Failure::RegistryUnavailable)?;
        Ok(Self {
            request,
            client,
            deadline,
        })
    }

    fn call(
        &self,
        method: &str,
        payload: Value,
        bound: usize,
    ) -> std::result::Result<Value, RemoteError> {
        let deadline = self.deadline.min(Instant::now() + RPC_TIME);
        self.client
            .call_bounded(method, payload, bound, Some(deadline))
    }

    fn checked(&self, method: &str, payload: Value, bound: usize) -> Result<Value> {
        self.call(method, payload, bound).map_err(|error| {
            if error.code == "permission_denied" || matches!(error.http_status, Some(401 | 403)) {
                Failure::PermissionDenied
            } else {
                Failure::RegistryUnavailable
            }
        })
    }

    pub(super) fn authenticate(&self) -> Result<()> {
        self.refresh_identity()?;
        self.history(OWNER_PROBE, None).map(|_| ())
    }

    pub(super) fn preview_heads(&self) -> Result<Heads> {
        let value = self.checked(
            "tracked_list",
            json!({"owner": self.request.owner}),
            MAX_METADATA,
        )?;
        let rows: Vec<Revision> =
            serde_json::from_value(value).map_err(|_| Failure::RegistryUnavailable)?;
        if rows.len() > MAX_HISTORY
            || rows.windows(2).any(|pair| pair[0].name >= pair[1].name)
            || rows.iter().any(|row| {
                row.owner != self.request.owner
                    || !super::valid_name(&row.name)
                    || !(1..=MAX_REVISION).contains(&row.revision)
                    || !package::canonical_digest(&row.digest)
            })
        {
            return Err(Failure::RegistryUnavailable);
        }
        Ok(Heads(
            rows.into_iter()
                .map(|row| (row.name.clone(), row))
                .collect(),
        ))
    }

    pub(super) fn refresh_identity(&self) -> Result<()> {
        let access = self.checked("tracked_access", json!({}), MAX_METADATA)?;
        if access != json!({"own": true, "operate": false, "review": false}) {
            return Err(Failure::PermissionDenied);
        }
        let info = self.checked("info", json!({}), MAX_METADATA)?;
        if info["store_id"].as_str() != Some(self.request.store_id.as_str()) {
            return Err(Failure::RegistryIdentityMismatch);
        }
        Ok(())
    }

    fn history(&self, name: &str, before: Option<u64>) -> Result<Vec<Revision>> {
        let raw = self.checked(
            "tracked_history",
            json!({"owner": self.request.owner, "name": name, "before_revision": before}),
            MAX_METADATA,
        )?;
        let rows: Vec<Revision> =
            serde_json::from_value(raw).map_err(|_| Failure::RegistryUnavailable)?;
        let mut last = before.unwrap_or(MAX_REVISION + 1);
        if rows.len() > MAX_HISTORY {
            return Err(Failure::RegistryUnavailable);
        }
        for row in &rows {
            if row.owner != self.request.owner
                || row.name != name
                || row.revision == 0
                || row.revision >= last
                || !package::canonical_digest(&row.digest)
            {
                return Err(Failure::RegistryUnavailable);
            }
            last = row.revision;
        }
        Ok(rows)
    }

    fn checked_package(
        &self,
        name: &str,
        expected_digest: &str,
        local: Option<&package::Tree>,
    ) -> bool {
        let Ok(package) = self.checked(
            "tracked_package",
            json!({"owner": self.request.owner, "name": name, "revision": 1}),
            MAX_PACKAGE_REPLY,
        ) else {
            return false;
        };
        let Some(encoded) = package["package_b64"].as_str() else {
            return false;
        };
        let Ok(data) = STANDARD.decode(encoded) else {
            return false;
        };
        let Ok(files) = package::unpack(&data) else {
            return false;
        };
        validation::validate(
            files.iter().map(|(path, file)| (path.as_str(), file)),
            Some(name),
        )
        .ok && package::tree_digest(&files) == expected_digest
            && local.is_none_or(|local| *local == files)
    }

    pub(super) fn preview(&self, heads: &Heads, name: &str, digest: &str) -> Observation {
        if Instant::now() >= self.deadline {
            return Observation::new(Status::Unconfirmed);
        }
        if let Some(head) = heads.0.get(name) {
            if head.revision == 1 {
                return self.verify_first(head, digest, Status::AlreadyBackedUp, None, 1);
            }
            let mut proof = Observation {
                status: Status::Unconfirmed,
                initial_revision: None,
                head_revision: Some(head.revision),
            };
            if let Ok(rows) = self.history(name, Some(2)) {
                if let Some(first) = rows.first() {
                    proof = self.verify_first(
                        first,
                        digest,
                        Status::AlreadyBackedUp,
                        None,
                        head.revision,
                    );
                }
            }
            return proof;
        }
        if heads.0.len() < MAX_HISTORY
            || heads
                .0
                .last_key_value()
                .is_some_and(|(last, _)| name < last.as_str())
        {
            return Observation {
                status: Status::Eligible,
                initial_revision: None,
                head_revision: Some(0),
            };
        }
        self.observe(
            name,
            digest,
            Status::AlreadyBackedUp,
            Status::Eligible,
            None,
        )
    }

    fn verify_first(
        &self,
        first: &Revision,
        digest: &str,
        present: Status,
        local: Option<&package::Tree>,
        head: u64,
    ) -> Observation {
        let status = if first.digest != digest {
            Status::Conflict
        } else if self.checked_package(&first.name, digest, local) {
            present
        } else {
            Status::Unconfirmed
        };
        Observation {
            status,
            initial_revision: Some(1),
            head_revision: Some(head),
        }
    }

    pub(super) fn observe(
        &self,
        name: &str,
        digest: &str,
        present: Status,
        absent: Status,
        local: Option<&package::Tree>,
    ) -> Observation {
        let Ok(history) = self.history(name, None) else {
            return Observation::new(Status::Unconfirmed);
        };
        let Some(head) = history.first() else {
            return Observation {
                status: absent,
                initial_revision: None,
                head_revision: Some(0),
            };
        };
        let unknown = Observation {
            status: Status::Unconfirmed,
            initial_revision: None,
            head_revision: Some(head.revision),
        };
        let older;
        let first = if let Some(first) = history.iter().find(|row| row.revision == 1) {
            Some(first)
        } else {
            let Ok(rows) = self.history(name, Some(2)) else {
                return unknown;
            };
            older = rows;
            older.first()
        };
        first.map_or(unknown, |first| {
            self.verify_first(first, digest, present, local, head.revision)
        })
    }

    pub(super) fn save(&self, name: &str, digest: &str, package: &[u8]) -> Delivery {
        let expected = &self.request.owner;
        let result = self.call(
            "tracked_save",
            json!({"owner": expected, "expected_revision": 0,
             "package_b64": remote_client::encode_package(package)}),
            MAX_METADATA,
        );
        match result {
            Ok(value) => {
                if serde_json::from_value::<Revision>(value).is_ok_and(|row| {
                    row.owner == *expected
                        && row.name == name
                        && row.revision == 1
                        && row.digest == digest
                        && row.saved_by.as_deref() == Some(expected.as_str())
                }) {
                    Delivery::Known
                } else {
                    Delivery::Invalid
                }
            }
            Err(error)
                if error.uncertain_delivery
                    || (error.http_status == Some(409) && error.code == "conflict")
                    || error.http_status.is_some_and(|status| status >= 500) =>
            {
                Delivery::Uncertain
            }
            _ => Delivery::Invalid,
        }
    }
}
