//! Advisory, read-only target plans for explicitly rooted native skill paths.
//!
//! Planning checks the current lexical path only, does not reserve it, and
//! writes nothing. Callers must separately acquire safe installation
//! descriptors and enforce managed-install policy before making changes.

use serde::Serialize;
use serde_json::{json, Value};
use std::{
    error::Error,
    fmt, fs, io,
    path::{Component, Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TargetPlan {
    pub harness: String,
    pub scope: String,
    pub root: String,
    pub target: String,
    pub managed_install: bool,
}

#[derive(Debug)]
pub enum TargetError {
    Unsupported { harness: String, scope: String },
    InvalidRoot,
    FilesystemRoot,
    MissingRoot { path: PathBuf },
    InvalidPath { path: PathBuf },
    Io(io::Error),
}

impl TargetError {
    pub fn details(&self) -> Value {
        match self {
            Self::Unsupported { harness, scope } => json!({"harness":harness,"scope":scope}),
            Self::MissingRoot { path } | Self::InvalidPath { path } => {
                json!({"path":path.to_string_lossy()})
            }
            _ => json!({}),
        }
    }
}

impl fmt::Display for TargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported { .. } => f.write_str("unsupported harness and scope"),
            Self::InvalidRoot => f.write_str("--root must name an existing directory without '..'"),
            Self::FilesystemRoot => f.write_str("--root cannot be the filesystem root"),
            Self::MissingRoot { .. } => f.write_str("--root must be an existing directory"),
            Self::InvalidPath { .. } => {
                f.write_str("named target paths cannot contain symlinks or non-directories")
            }
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl Error for TargetError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

fn preset(harness: &str, scope: &str) -> Option<(&'static str, bool)> {
    match (harness, scope) {
        ("codex", "project" | "profile") | ("pi", "project") => Some((".agents/skills", true)),
        ("claude-code", "project" | "profile") => Some((".claude/skills", true)),
        ("hermes", "profile")
        | ("openclaw", "project" | "profile")
        | ("opencode" | "pi", "profile") => Some(("skills", true)),
        ("opencode", "project") => Some((".opencode/skills", true)),
        ("soulsteads", "profile") => Some(("skills", false)),
        _ => None,
    }
}

fn lexical_root(root: &str) -> Result<PathBuf, TargetError> {
    let path = Path::new(root);
    if root.is_empty() || path.components().any(|part| part == Component::ParentDir) {
        return Err(TargetError::InvalidRoot);
    }
    let raw = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir().map_err(TargetError::Io)?.join(path)
    };
    // Collection collapses redundant separators and '.' without resolving a
    // symlink or accepting a different caller-selected directory.
    let base: PathBuf = raw.components().collect();
    if base == Path::new("/") {
        return Err(TargetError::FilesystemRoot);
    }
    Ok(base)
}

fn string_path(path: PathBuf) -> Result<String, TargetError> {
    path.into_os_string().into_string().map_err(|_| {
        TargetError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            "configured path is not valid UTF-8",
        ))
    })
}

pub fn plan_target(harness: &str, scope: &str, root: &str) -> Result<TargetPlan, TargetError> {
    let (relative, managed_install) =
        preset(harness, scope).ok_or_else(|| TargetError::Unsupported {
            harness: harness.into(),
            scope: scope.into(),
        })?;
    let base = lexical_root(root)?;
    let target = base.join(relative);
    let ancestors: Vec<_> = target.ancestors().collect();
    for directory in ancestors.into_iter().rev() {
        match fs::symlink_metadata(directory) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(TargetError::InvalidPath {
                    path: directory.to_owned(),
                });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if base.starts_with(directory) {
                    return Err(TargetError::MissingRoot {
                        path: directory.to_owned(),
                    });
                }
                break;
            }
            Err(error) => return Err(TargetError::Io(error)),
        }
    }

    Ok(TargetPlan {
        harness: harness.into(),
        scope: scope.into(),
        root: string_path(base)?,
        target: string_path(target)?,
        managed_install,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn matches_all_python_preset_outputs_on_an_empty_root() {
        // Oracle outputs from Python plan_target() for /tmp, rebased to this
        // disposable directory to avoid making assertions about the host.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        let oracle: Vec<Value> = serde_json::from_str(r#"[{"harness":"codex","scope":"project","root":"/tmp","target":"/tmp/.agents/skills","managed_install":true},{"harness":"codex","scope":"profile","root":"/tmp","target":"/tmp/.agents/skills","managed_install":true},{"harness":"claude-code","scope":"project","root":"/tmp","target":"/tmp/.claude/skills","managed_install":true},{"harness":"claude-code","scope":"profile","root":"/tmp","target":"/tmp/.claude/skills","managed_install":true},{"harness":"hermes","scope":"profile","root":"/tmp","target":"/tmp/skills","managed_install":true},{"harness":"openclaw","scope":"project","root":"/tmp","target":"/tmp/skills","managed_install":true},{"harness":"openclaw","scope":"profile","root":"/tmp","target":"/tmp/skills","managed_install":true},{"harness":"opencode","scope":"project","root":"/tmp","target":"/tmp/.opencode/skills","managed_install":true},{"harness":"opencode","scope":"profile","root":"/tmp","target":"/tmp/skills","managed_install":true},{"harness":"pi","scope":"project","root":"/tmp","target":"/tmp/.agents/skills","managed_install":true},{"harness":"pi","scope":"profile","root":"/tmp","target":"/tmp/skills","managed_install":true},{"harness":"soulsteads","scope":"profile","root":"/tmp","target":"/tmp/skills","managed_install":false}]"#).unwrap();
        for mut expected in oracle {
            let (harness, scope) = (
                expected["harness"].as_str().unwrap(),
                expected["scope"].as_str().unwrap(),
            );
            let plan = plan_target(harness, scope, root).unwrap();
            expected["target"] =
                format!("{}{}", root, &expected["target"].as_str().unwrap()[4..]).into();
            expected["root"] = root.into();
            assert_eq!(serde_json::to_value(plan).unwrap(), expected);
        }
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    }

    #[test]
    fn errors_have_python_messages_and_structured_details() {
        let error = plan_target("hermes", "project", "").unwrap_err();
        assert_eq!(error.to_string(), "unsupported harness and scope");
        assert_eq!(
            error.details(),
            json!({"harness":"hermes","scope":"project"})
        );
        assert!(matches!(
            plan_target("codex", "project", "/tmp/../tmp"),
            Err(TargetError::InvalidRoot)
        ));
        assert!(matches!(
            plan_target("codex", "project", "//"),
            Err(TargetError::FilesystemRoot)
        ));
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent");
        let error = plan_target("codex", "project", missing.to_str().unwrap()).unwrap_err();
        assert_eq!(error.to_string(), "--root must be an existing directory");
        assert_eq!(error.details(), json!({"path":missing}));
    }

    #[test]
    fn refuses_existing_symlinks_and_nondirectories() {
        let dir = tempfile::tempdir().unwrap();
        let unknown = dir.path().join("safe");
        fs::create_dir(&unknown).unwrap();
        let alias = dir.path().join("alias");
        symlink(&unknown, &alias).unwrap();
        let err = plan_target("codex", "profile", alias.to_str().unwrap()).unwrap_err();
        assert_eq!(err.details(), json!({"path":alias}));
        let child = unknown.join(".agents");
        fs::write(&child, "ordinary file").unwrap();
        let err = plan_target("codex", "profile", unknown.to_str().unwrap()).unwrap_err();
        assert!(matches!(&err, TargetError::InvalidPath { .. }));
        assert_eq!(err.details(), json!({"path":child}));
    }
}
