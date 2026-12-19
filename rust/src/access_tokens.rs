//! Read and maintain the Python-compatible, hash-only registry access table.
use rustix::fs::{fchmod, mkdirat, statat};
use rustix::fs::{open, openat, renameat, unlinkat, AtFlags, FlockOperation, Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
};

const MAX_BYTES: u64 = 4 * 1024 * 1024;
type Tokens = BTreeMap<String, Entry>;

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    actor: String,
    kind: String,
    created_at: String,
    #[serde(default, skip_serializing_if = "is_false")]
    tracked_operator: bool,
}
fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone)]
pub struct Actor {
    pub actor: String,
    pub kind: String,
    pub authenticated: bool,
    pub tracked_operator: bool,
}

fn denied(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn check(file: &File, directory: bool) -> io::Result<()> {
    let meta = file.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o022 != 0
        || if directory {
            !meta.is_dir()
        } else {
            !meta.is_file() || meta.nlink() != 1
        }
    {
        return Err(denied("unsafe Skillstore access storage"));
    }
    Ok(())
}

fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}
fn open_root(root: &Path) -> io::Result<File> {
    let root = File::from(open(root, dir_flags(), Mode::empty())?);
    check(&root, true)?;
    Ok(root)
}

fn open_access(root: &File) -> io::Result<Option<File>> {
    match openat(root, "access", dir_flags(), Mode::empty()) {
        Ok(fd) => {
            let access = File::from(fd);
            check(&access, true)?;
            Ok(Some(access))
        }
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(_) => Err(denied("unsafe Skillstore access directory")),
    }
}

fn load(access: &File) -> io::Result<Tokens> {
    let fd = match openat(
        access,
        "tokens.json",
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(Tokens::new()),
        Err(_) => return Err(denied("unsafe Skillstore token file")),
    };
    let file = File::from(fd);
    check(&file, false)?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid("Skillstore token file is too large"));
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid("invalid Skillstore token table"))
}

fn digest(token: &str) -> String {
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

/// A missing header does not imply permission; the caller enforces its anonymous-read policy.
pub fn authenticate(root: &Path, authorization: Option<&str>) -> io::Result<Option<Actor>> {
    let Some(header) = authorization.filter(|header| !header.is_empty()) else {
        return Ok(None);
    };
    let token = header
        .strip_prefix("Bearer ")
        .ok_or_else(|| denied("unsupported Authorization scheme"))?
        .trim();
    if token.is_empty() || token.len() > 512 {
        return Err(denied("unknown or revoked access token"));
    }
    let root = open_root(root)?;
    let tokens = match open_access(&root)? {
        Some(access) => load(&access)?,
        None => Tokens::new(),
    };
    let entry = tokens
        .get(&digest(token))
        .filter(|entry| !entry.actor.is_empty() && is_kind(&entry.kind))
        .ok_or_else(|| denied("unknown or revoked access token"))?;
    Ok(Some(Actor {
        actor: entry.actor.clone(),
        kind: entry.kind.clone(),
        authenticated: true,
        tracked_operator: entry.tracked_operator && entry.kind == "human",
    }))
}

fn is_kind(value: &str) -> bool {
    matches!(value, "human" | "agent" | "service")
}

fn random_hex() -> io::Result<String> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes)
        .map_err(|_| io::Error::other("secure random source unavailable"))?;
    Ok(bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .concat())
}

fn private_file(dir: &File, name: &str) -> io::Result<File> {
    Ok(File::from(openat(
        dir,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?))
}

fn lock(root: &File) -> io::Result<crate::platform::FlockGuard<File>> {
    let file = File::from(openat(
        root,
        ".lock",
        OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )?);
    check(&file, false)?;
    let file =
        crate::platform::FlockGuard::acquire(file, FlockOperation::NonBlockingLockExclusive)?;
    match statat(root, ".transaction.json", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => {
            return Err(invalid(
                "registry transaction pending; recover before changing access tokens",
            ))
        }
        Err(rustix::io::Errno::NOENT) => {}
        Err(e) => return Err(e.into()),
    }
    Ok(file)
}

fn save(access: &File, tokens: &Tokens) -> io::Result<()> {
    let mut bytes =
        serde_json::to_vec_pretty(tokens).map_err(|_| invalid("invalid Skillstore token table"))?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid("Skillstore token file is too large"));
    }
    let name = format!(".tokens-{}", random_hex()?);
    let mut file = private_file(access, &name)?;
    fchmod(&file, Mode::RUSR | Mode::WUSR)?;
    let result = file
        .write_all(&bytes)
        .and_then(|_| file.sync_all())
        .and_then(|_| {
            renameat(access, name.as_str(), access, "tokens.json").map_err(io::Error::from)
        });
    if result.is_err() {
        let _ = unlinkat(access, name.as_str(), AtFlags::empty());
    }
    result?;
    access.sync_all()
}

/// Token output is create-only and mode 0600. Validate actor naming in the caller.
pub fn mint_to_file(
    root: &Path,
    actor: &str,
    kind: &str,
    tracked_operator: bool,
    created_at: &str,
    output: &Path,
) -> io::Result<()> {
    if actor.is_empty() || !is_kind(kind) || (tracked_operator && kind != "human") {
        return Err(invalid("invalid Skillstore token actor or kind"));
    }
    let root = open_root(root)?;
    let _lock = lock(&root)?;
    let access = match open_access(&root)? {
        Some(access) => access,
        None => {
            mkdirat(&root, "access", Mode::RUSR | Mode::WUSR | Mode::XUSR)?;
            let access = open_access(&root)?
                .ok_or_else(|| invalid("Skillstore access directory is missing"))?;
            access.sync_all()?;
            root.sync_all()?;
            access
        }
    };
    let mut tokens = load(&access)?;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let mut entropy = [0u8; 24];
    getrandom::fill(&mut entropy)
        .map_err(|_| io::Error::other("secure random source unavailable"))?;
    let token = format!("sks_{}", URL_SAFE_NO_PAD.encode(entropy));
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let output_dir = open_root(parent)?;
    let filename = output
        .file_name()
        .ok_or_else(|| invalid("invalid token output filename"))?;
    let mut output = File::from(openat(
        &output_dir,
        filename,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    fchmod(&output, Mode::RUSR | Mode::WUSR)?;
    tokens.insert(
        digest(&token),
        Entry {
            actor: actor.into(),
            kind: kind.into(),
            tracked_operator,
            created_at: created_at.into(),
        },
    );
    let result = output
        .write_all(token.as_bytes())
        .and_then(|_| output.write_all(b"\n"))
        .and_then(|_| output.sync_all())
        .and_then(|_| output_dir.sync_all())
        .and_then(|_| save(&access, &tokens));
    if result.is_err() {
        let _ = unlinkat(&output_dir, filename, AtFlags::empty());
    }
    result
}

pub fn revoke(root: &Path, actor: &str) -> io::Result<usize> {
    let root = open_root(root)?;
    let _lock = lock(&root)?;
    let Some(access) = open_access(&root)? else {
        return Ok(0);
    };
    let mut tokens = load(&access)?;
    let before = tokens.len();
    tokens.retain(|_, entry| entry.actor != actor);
    let removed = before - tokens.len();
    if removed != 0 {
        save(&access, &tokens)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{symlink, DirBuilderExt, PermissionsExt},
        path::PathBuf,
    };

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("skillstore-token-test-{}", random_hex().unwrap()));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            fs::DirBuilder::new()
                .mode(0o700)
                .create(path.join("access"))
                .unwrap();
            fs::write(path.join(".lock"), b"").unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn python_hash_store_and_native_mint_revoke_interoperate() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let table = root.join("access/tokens.json");
        let old = "sks_fixture_only";
        fs::write(&table, serde_json::to_vec(&serde_json::json!({
            digest(old): {"actor":"reader","kind":"human","created_at":"2026-12-16T00:00:00Z","tracked_operator":true}
        })).unwrap()).unwrap();
        let identity = authenticate(root, Some(&format!("Bearer {old}")))
            .unwrap()
            .unwrap();
        assert!(identity.authenticated && identity.tracked_operator);
        assert_eq!(identity.actor, "reader");
        assert_eq!(identity.kind, "human");
        assert!(authenticate(root, None).unwrap().is_none());

        let output = root.join("issued");
        mint_to_file(
            root,
            "worker",
            "agent",
            false,
            "2026-12-16T00:00:00Z",
            &output,
        )
        .unwrap();
        assert_eq!(
            fs::metadata(&output).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let token = fs::read_to_string(&output).unwrap();
        assert!(!fs::read_to_string(&table).unwrap().contains(token.trim()));
        assert_eq!(
            authenticate(root, Some(&format!("Bearer {}", token.trim())))
                .unwrap()
                .unwrap()
                .actor,
            "worker"
        );
        assert!(mint_to_file(
            root,
            "worker",
            "agent",
            false,
            "2026-12-16T00:00:00Z",
            &output
        )
        .is_err());
        assert_eq!(revoke(root, "worker").unwrap(), 1);
        assert!(authenticate(root, Some(&format!("Bearer {}", token.trim()))).is_err());
        assert!(authenticate(root, Some(&format!("Bearer {old}"))).is_ok());
    }

    #[test]
    fn refuses_symlinked_access_table() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let target = root.join("target.json");
        fs::write(&target, "{}").unwrap();
        symlink(&target, root.join("access/tokens.json")).unwrap();
        assert!(authenticate(root, Some("Bearer sks_fixture_only")).is_err());
        assert!(revoke(root, "worker").is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "{}");
    }
}
