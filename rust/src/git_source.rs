//! Package exact committed files with Git CLI (no shell or interactive prompts).
use crate::{
    package::{self, File, Tree, MAX_FILES, MAX_FILE_BYTES, MAX_TOTAL_BYTES},
    validation,
};
use reqwest::Url;
use rustix::process::{kill_process_group, Pid, Signal};
use serde_json::{json, Value};
use std::{
    env,
    ffi::OsString,
    io::{self, Read},
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, SyncSender},
    thread,
    time::{Duration, Instant},
};

pub const LOCAL_SOURCE: &str = "local:git";
const TREE_LIMIT: usize = 512 * 1024;
const URL_ERROR: &str = "Git source must be a credential-free HTTPS URL without query or fragment";
const FETCH_ERROR: &str =
    "cannot fetch the Git revision over HTTPS; check the URL, TLS trust, access and ref";

#[derive(Debug)]
pub struct GitSourceError {
    pub code: &'static str,
    pub message: String,
    pub details: Value,
    sha256_mismatch: bool,
}

impl GitSourceError {
    fn usage(message: impl Into<String>) -> Self {
        Self {
            code: "usage_error",
            message: message.into(),
            details: json!({}),
            sha256_mismatch: false,
        }
    }
    fn failed(message: impl Into<String>) -> Self {
        Self {
            code: "validation_failed",
            message: message.into(),
            details: json!({}),
            sha256_mismatch: false,
        }
    }
}

impl std::fmt::Display for GitSourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for GitSourceError {}

pub fn https_source(uri: &str) -> Result<&str, GitSourceError> {
    let fail = || GitSourceError::usage(URL_ERROR);
    if uri.len() > 4096
        || uri
            .chars()
            .any(|ch| ch.is_whitespace() || ch < ' ' || matches!(ch, '?' | '#' | '\\'))
    {
        return Err(fail());
    }
    let raw = uri.strip_prefix("https://").ok_or_else(fail)?;
    let authority = raw.split('/').next().unwrap_or_default();
    let parsed = Url::parse(uri).map_err(|_| fail())?;
    if authority.is_empty()
        || authority.contains(['%', '@'])
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path().trim_matches('/').is_empty()
    {
        return Err(fail());
    }
    Ok(uri)
}

fn is_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_revision(value: &str) -> bool {
    value.len() <= 255
        && (value == "HEAD"
            || is_oid(value)
            || ["refs/heads/", "refs/tags/", "refs/remotes/"]
                .iter()
                .any(|prefix| {
                    value.strip_prefix(*prefix).is_some_and(|name| {
                        !name.is_empty()
                            && name.bytes().all(|b| {
                                b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-')
                            })
                    })
                }))
}

fn valid_relative(value: &str) -> bool {
    !value.contains('\\')
        && !value.chars().any(|ch| ch < ' ')
        && value
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.'))
}

/// Select exactly one source, validate package contents, and return the
/// immutable repository/commit/path provenance to persist with submissions.
pub fn git_files(
    repo: Option<&Path>,
    path: &str,
    revision: &str,
    uri: Option<&str>,
    remote: Option<&str>,
    expected_name: Option<&str>,
) -> Result<(Tree, Value), GitSourceError> {
    let repo = repo.filter(|p| !p.as_os_str().is_empty());
    let remote = remote.filter(|uri| !uri.is_empty());
    if repo.is_some() == remote.is_some() {
        return Err(GitSourceError::usage("select exactly one --repo or --git-remote (or SKILLSTORE_GIT_REPO or SKILLSTORE_GIT_REMOTE)"));
    }
    if path.len() > 4096 || !valid_relative(path) {
        return Err(GitSourceError::usage(
            "Git skill path must be a relative directory without hidden or dot components",
        ));
    }
    if !valid_revision(revision) {
        return Err(GitSourceError::usage("Git revision must be HEAD, a full commit ID, or an explicit refs/heads, refs/tags or refs/remotes name"));
    }
    if let Some(remote) = remote {
        if uri.is_some() {
            return Err(GitSourceError::usage(
                "--source is for local checkouts; --git-remote is already the source URL",
            ));
        }
        if revision.starts_with("refs/remotes/") {
            return Err(GitSourceError::usage(
                "select a branch or tag on the Git server, not a local refs/remotes ref",
            ));
        }
        return remote_files(https_source(remote)?, path, revision, expected_name);
    }
    let uri = match uri {
        None | Some(LOCAL_SOURCE) => LOCAL_SOURCE,
        Some(uri) => https_source(uri)?,
    };
    let root = repo.expect("one source already selected");
    if !root.is_absolute()
        || !root.is_dir()
        || !root
            .join(".git")
            .symlink_metadata()
            .is_ok_and(|entry| entry.is_file() || entry.is_dir())
    {
        return Err(GitSourceError::usage(
            "Git source requires the absolute root of a local checkout",
        ));
    }
    committed_files(
        root,
        path,
        revision,
        uri,
        expected_name,
        None,
        is_oid(revision).then_some(revision),
    )
}

type Environment = Vec<(OsString, OsString)>;

fn isolated_remote_env(root: &Path) -> Result<Environment, GitSourceError> {
    let mut result = vec![
        (
            "PATH".into(),
            env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        ),
        ("HOME".into(), root.as_os_str().to_owned()),
        ("XDG_CONFIG_HOME".into(), root.as_os_str().to_owned()),
    ];
    if let Some(ca) = env::var_os("SSL_CERT_FILE").filter(|ca| !ca.is_empty()) {
        if !Path::new(&ca).is_absolute() {
            return Err(GitSourceError::usage(
                "SSL_CERT_FILE must be an absolute path for Git remote access",
            ));
        }
        result.push(("GIT_SSL_CAINFO".into(), ca));
    }
    Ok(result)
}

fn remote_files(
    uri: &str,
    path: &str,
    revision: &str,
    expected_name: Option<&str>,
) -> Result<(Tree, Value), GitSourceError> {
    for sha256 in [false, true] {
        let scratch = tempfile::Builder::new()
            .prefix("skillstore-git-")
            .tempdir()
            .map_err(|_| GitSourceError::failed("cannot create temporary Git directory"))?;
        let root = scratch.path();
        let env = isolated_remote_env(root)?;
        let mut init = vec!["init", "--bare", "--quiet", "--template="];
        if sha256 {
            init.push("--object-format=sha256");
        }
        init.push(".");
        git(root, 4096, &init, Some(&env), false)?;
        let args = [
            "-c",
            "http.sslVerify=true",
            "-c",
            "http.followRedirects=false",
            "-c",
            "fetch.fsckObjects=true",
            "fetch",
            "--quiet",
            "--depth=1",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-auto-gc",
            "--",
            uri,
            revision,
        ];
        match git(root, 4096, &args, Some(&env), true) {
            Ok(_) => {
                return committed_files(
                    root,
                    path,
                    "FETCH_HEAD",
                    uri,
                    expected_name,
                    Some(&env),
                    is_oid(revision).then_some(revision),
                )
            }
            Err(error) if !sha256 && error.sha256_mismatch => {}
            Err(error) => return Err(error),
        }
    }
    Err(GitSourceError::failed(FETCH_ERROR))
}

fn committed_files(
    root: &Path,
    path: &str,
    revision: &str,
    uri: &str,
    expected_name: Option<&str>,
    env: Option<&Environment>,
    pinned: Option<&str>,
) -> Result<(Tree, Value), GitSourceError> {
    let raw = git(
        root,
        128,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{revision}^{{commit}}"),
        ],
        env,
        false,
    )?;
    let commit = std::str::from_utf8(&raw)
        .map(str::trim)
        .ok()
        .filter(|commit| is_oid(commit) && pinned.is_none_or(|pinned| pinned == *commit))
        .ok_or_else(|| GitSourceError::failed("Git did not resolve an exact commit ID"))?;
    let rows = git(
        root,
        TREE_LIMIT,
        &[
            "ls-tree",
            "-r",
            "-l",
            "-z",
            "--full-tree",
            commit,
            "--",
            path,
        ],
        env,
        false,
    )?;
    let mut files = Tree::new();
    let (mut total, prefix) = (0usize, format!("{path}/"));
    if !rows.is_empty() {
        let rows = rows.strip_suffix(b"\0").ok_or_else(tree_error)?;
        for row in rows.split(|&byte| byte == b'\0') {
            let mark = row
                .iter()
                .position(|&byte| byte == b'\t')
                .ok_or_else(tree_error)?;
            let header = std::str::from_utf8(&row[..mark]).map_err(|_| tree_error())?;
            let name = std::str::from_utf8(&row[mark + 1..]).map_err(|_| {
                GitSourceError::failed("Git skill contains a filename that is not UTF-8")
            })?;
            let mut fields = header.split_ascii_whitespace();
            let mode = fields.next().ok_or_else(tree_error)?;
            let kind = fields.next().ok_or_else(tree_error)?;
            let blob = fields.next().ok_or_else(tree_error)?;
            let length = fields.next().ok_or_else(tree_error)?;
            if fields.next().is_some() {
                return Err(tree_error());
            }
            let relative = name.strip_prefix(&prefix).filter(|_| kind == "blob" && matches!(mode, "100644" | "100755"))
                .ok_or_else(|| GitSourceError::failed("Git skill must be a directory of regular files, without links or submodules"))?;
            if !valid_relative(relative) || !is_oid(blob) || files.contains_key(relative) {
                return Err(GitSourceError::failed(
                    "Git skill contains hidden or invalid entries",
                ));
            }
            package::path_check(relative).map_err(|_| {
                GitSourceError::failed("Git skill contains hidden or invalid entries")
            })?;
            let size: usize = length.parse().map_err(|_| tree_error())?;
            if files.len() >= MAX_FILES || size > MAX_FILE_BYTES || size > MAX_TOTAL_BYTES - total {
                return Err(GitSourceError::failed("Git source exceeds package limits"));
            }
            let content = git(root, size, &["cat-file", "blob", blob], env, false)?;
            if content.len() != size {
                return Err(GitSourceError::failed(
                    "Git blob size does not match its tree entry",
                ));
            }
            total += size;
            files.insert(
                relative.to_string(),
                File {
                    content,
                    executable: mode == "100755",
                },
            );
        }
    }
    let report = validation::validate(
        files.iter().map(|(path, file)| (path.as_str(), file)),
        expected_name,
    );
    if !report.ok {
        let mut error = GitSourceError::failed(format!(
            "package failed validation: {}",
            report.errors.join("; ")
        ));
        error.details = json!({"report":report});
        return Err(error);
    }
    Ok((
        files,
        json!({"type":"git","uri":uri,"revision":commit,"path":path}),
    ))
}

fn tree_error() -> GitSourceError {
    GitSourceError::failed("Git returned an invalid tree entry")
}

struct Running(Child, bool);
impl Drop for Running {
    fn drop(&mut self) {
        if !self.1 {
            if let Some(pid) = i32::try_from(self.0.id()).ok().and_then(Pid::from_raw) {
                let _ = kill_process_group(pid, Signal::KILL);
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

enum Pipe {
    Data(bool, Vec<u8>),
    End,
    Error,
}

fn pipe_thread(mut reader: impl Read + Send + 'static, stderr: bool, channel: SyncSender<Pipe>) {
    thread::spawn(move || {
        let mut chunk = vec![0; 65_536];
        loop {
            let event = match reader.read(&mut chunk) {
                Ok(0) => Pipe::End,
                Ok(n) => Pipe::Data(stderr, chunk[..n].to_vec()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => Pipe::Error,
            };
            let terminal = matches!(event, Pipe::End | Pipe::Error);
            if channel.send(event).is_err() || terminal {
                break;
            }
        }
    });
}

fn git(
    root: &Path,
    limit: usize,
    args: &[&str],
    environment: Option<&Environment>,
    fetch: bool,
) -> Result<Vec<u8>, GitSourceError> {
    let mut command = Command::new("git");
    command.env_clear();
    if let Some(environment) = environment {
        command.envs(environment.iter().map(|(key, value)| (key, value)));
    } else {
        command.envs(env::vars_os().filter(|(key, _)| !key.to_string_lossy().starts_with("GIT_")));
    }
    let failure = if fetch {
        FETCH_ERROR
    } else {
        "cannot read the requested Git revision or path"
    };
    let timeout = if fetch {
        "timed out fetching the Git remote"
    } else {
        "timed out reading Git objects"
    };
    let child = command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", if fetch { "https" } else { "" })
        .args(["--no-optional-locks", "--literal-pathspecs", "-C"])
        .arg(root)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if fetch { Stdio::piped() } else { Stdio::null() })
        .process_group(0)
        .spawn()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                GitSourceError::usage("Git-backed skills require the git executable")
            } else {
                GitSourceError::failed(failure)
            }
        })?;
    let mut child = Running(child, false);
    let (channel, events) = mpsc::sync_channel(2);
    pipe_thread(
        child
            .0
            .stdout
            .take()
            .ok_or_else(|| GitSourceError::failed(failure))?,
        false,
        channel.clone(),
    );
    let mut open = 1;
    if let Some(stderr) = child.0.stderr.take() {
        pipe_thread(stderr, true, channel.clone());
        open += 1;
    }
    drop(channel);
    let deadline = Instant::now() + Duration::from_secs(if fetch { 30 } else { 15 });
    let (mut output, mut diagnostics) = (Vec::new(), Vec::new());
    while open > 0 {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| GitSourceError::failed(timeout))?;
        match events.recv_timeout(remaining) {
            Ok(Pipe::Data(true, bytes)) => {
                diagnostics.extend_from_slice(&bytes[..bytes.len().min(4096 - diagnostics.len())])
            }
            Ok(Pipe::Data(false, bytes)) => {
                if bytes.len() > limit - output.len() {
                    return Err(GitSourceError::failed("Git source exceeds package limits"));
                }
                output.extend_from_slice(&bytes);
            }
            Ok(Pipe::End) => open -= 1,
            Err(mpsc::RecvTimeoutError::Timeout) => return Err(GitSourceError::failed(timeout)),
            _ => return Err(GitSourceError::failed(failure)),
        }
    }
    let status = loop {
        if let Some(status) = child
            .0
            .try_wait()
            .map_err(|_| GitSourceError::failed(failure))?
        {
            break status;
        }
        if Instant::now() >= deadline {
            return Err(GitSourceError::failed(timeout));
        }
        thread::sleep(Duration::from_millis(5));
    };
    child.1 = true;
    if !status.success() {
        let mut error = GitSourceError::failed(failure);
        error.sha256_mismatch = diagnostics
            .windows(b"mismatched algorithms: client sha1; server sha256".len())
            .any(|row| row == b"mismatched algorithms: client sha1; server sha256");
        return Err(error);
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{symlink, PermissionsExt},
    };

    fn fixture_git(root: &Path, args: &[&str]) -> Vec<u8> {
        let out = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "fixture Git failed");
        out.stdout
    }

    fn checkout() -> (tempfile::TempDir, String) {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        fixture_git(
            root,
            &[
                "init",
                "--quiet",
                "--initial-branch=main",
                "--template=",
                ".",
            ],
        );
        fs::create_dir_all(root.join("skills/fixture")).unwrap();
        fs::write(root.join("skills/fixture/SKILL.md"),
            b"---\nname: fixture\ndescription: A testing fixture.\n---\nCommitted working instructions.\n").unwrap();
        let script = root.join("skills/fixture/echo.sh");
        fs::write(&script, b"#!/bin/sh\nprintf 'hello\\n'\n").unwrap();
        fs::set_permissions(script, fs::Permissions::from_mode(0o755)).unwrap();
        fixture_git(root, &["add", "--", "skills"]);
        fixture_git(root, &["commit", "--quiet", "-m", "fixture"]);
        let commit = String::from_utf8(fixture_git(root, &["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .to_string();
        (repo, commit)
    }

    #[test]
    fn reads_committed_bytes_mode_and_exact_provenance_not_worktree() {
        let (repo, commit) = checkout();
        let root = repo.path();
        fs::write(root.join("skills/fixture/SKILL.md"), b"uncommitted").unwrap();
        fs::write(root.join("skills/fixture/new"), b"untracked").unwrap();
        for revision in ["HEAD", "refs/heads/main", commit.as_str()] {
            let (files, source) = git_files(
                Some(root),
                "skills/fixture",
                revision,
                None,
                None,
                Some("fixture"),
            )
            .unwrap();
            assert_eq!(files.len(), 2);
            assert!(files["SKILL.md"]
                .content
                .ends_with(b"Committed working instructions.\n"));
            assert!(files["echo.sh"].executable);
            assert_eq!(
                source,
                json!({"type":"git","uri":"local:git","revision":commit,"path":"skills/fixture"})
            );
        }
        let (_, source) = git_files(
            Some(root),
            "skills/fixture",
            "HEAD",
            Some("https://example.invalid/soul/repo"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(source["uri"], "https://example.invalid/soul/repo");
    }

    #[test]
    fn rejects_hidden_symlink_submodule_and_invalid_boundaries() {
        let (repo, commit) = checkout();
        let root = repo.path();
        for path in [
            "/skills/fixture",
            "../fixture",
            "skills//fixture",
            "skills/.hidden",
        ] {
            assert_eq!(
                git_files(Some(root), path, "HEAD", None, None, None)
                    .unwrap_err()
                    .code,
                "usage_error"
            );
        }
        for revision in ["main", "HEAD~1", "--help", "refs/pull/1/head"] {
            assert_eq!(
                git_files(Some(root), "skills/fixture", revision, None, None, None)
                    .unwrap_err()
                    .code,
                "usage_error"
            );
        }
        fs::write(root.join("skills/fixture/.hidden"), b"hidden").unwrap();
        fixture_git(root, &["add", "--", "skills/fixture/.hidden"]);
        fixture_git(root, &["commit", "--quiet", "-m", "hidden"]);
        assert!(
            git_files(Some(root), "skills/fixture", "HEAD", None, None, None)
                .unwrap_err()
                .message
                .contains("hidden")
        );
        fixture_git(root, &["reset", "--hard", &commit]);
        symlink("../other", root.join("skills/fixture/link")).unwrap();
        fixture_git(root, &["add", "--", "skills/fixture/link"]);
        fixture_git(root, &["commit", "--quiet", "-m", "symlink"]);
        assert!(
            git_files(Some(root), "skills/fixture", "HEAD", None, None, None)
                .unwrap_err()
                .message
                .contains("without links or submodules")
        );
        fixture_git(root, &["reset", "--hard", &commit]);
        fixture_git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{commit},skills/fixture/gitlink"),
            ],
        );
        fixture_git(root, &["commit", "--quiet", "-m", "gitlink"]);
        assert!(
            git_files(Some(root), "skills/fixture", "HEAD", None, None, None)
                .unwrap_err()
                .message
                .contains("without links or submodules")
        );
    }

    #[test]
    fn strict_source_url_policy_and_bounded_git_output() {
        for uri in [
            "http://example.invalid/path",
            "https://user@example.invalid/path",
            "https://example.invalid/path?q=1",
            "https://example.invalid/path#x",
            "https://%65xample.invalid/path",
            "https://example.invalid:65536/path",
            "https://example.invalid/",
            "https://example.invalid/../",
            "https://example.invalid/a\\b",
        ] {
            assert_eq!(https_source(uri).unwrap_err().code, "usage_error");
        }
        assert_eq!(
            https_source("https://example.invalid/user/repo").unwrap(),
            "https://example.invalid/user/repo"
        );
        let (repo, _) = checkout();
        assert!(git(repo.path(), 1, &["rev-parse", "HEAD"], None, false)
            .unwrap_err()
            .message
            .contains("exceeds package limits"));
    }
}
