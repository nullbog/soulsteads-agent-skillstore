//! Inert native service definitions for a local private Skillstore listener.
//!
//! Plan validation never initializes or reads registry metadata. Installation
//! writes one new unit only, and never invokes systemd or launchctl.

use rustix::{
    fd::OwnedFd,
    fs::{self, Access, AtFlags, FileType, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use std::{
    env,
    error::Error,
    fmt,
    fs::{self as stdfs, File},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    process::Command,
};

pub const UNIT_NAME: &str = "soulsteads-agent-skillstore.service";
pub const LAUNCHD_LABEL: &str = "org.soulsteads.skillstore";
const DIR: Mode = Mode::from_bits_retain(0o700);
const PRIVATE: Mode = Mode::from_bits_retain(0o600);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    User,
    System,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ServicePlan {
    pub path: PathBuf,
    pub unit: String,
}

#[derive(Debug)]
pub enum ServiceError {
    Usage(&'static str),
    Io(&'static str, io::Error),
    PublishedButNotSynced(io::Error),
}
impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) => f.write_str(message),
            Self::Io(step, error) => write!(f, "{step}: {error}"),
            Self::PublishedButNotSynced(error) => write!(
                f,
                "service unit published but final cleanup or sync failed: {error}"
            ),
        }
    }
}
impl Error for ServiceError {}

fn io_step(step: &'static str) -> impl FnOnce(Errno) -> ServiceError {
    move |error| ServiceError::Io(step, error.into())
}

fn store_path(raw: Option<&Path>) -> Result<PathBuf, ServiceError> {
    let path = raw
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or(ServiceError::Usage(
            "service install requires an explicit absolute --store path",
        ))?;
    if !path.is_absolute() {
        return Err(ServiceError::Usage("service --store path must be absolute"));
    }
    let metadata = stdfs::symlink_metadata(path)
        .map_err(|_| ServiceError::Usage("service --store path must be an existing directory"))?;
    if !metadata.file_type().is_dir() {
        return Err(ServiceError::Usage(
            "service --store path must be an existing directory, not a symlink",
        ));
    }
    stdfs::canonicalize(path)
        .map_err(|_| ServiceError::Usage("service --store path must be an existing directory"))
}

fn launcher(path: &Path) -> Result<PathBuf, ServiceError> {
    if !path.is_absolute() {
        return Err(ServiceError::Usage(
            "installed service launcher must be an absolute path",
        ));
    }
    let path = stdfs::canonicalize(path)
        .map_err(|_| ServiceError::Usage("installed service launcher is unavailable"))?;
    let metadata = stdfs::metadata(&path)
        .map_err(|_| ServiceError::Usage("installed service launcher is unavailable"))?;
    if !metadata.is_file() || fs::access(&path, Access::EXEC_OK).is_err() {
        return Err(ServiceError::Usage(
            "installed service launcher must be an executable regular file",
        ));
    }
    Ok(path)
}

pub fn invoked_executable(argv0: &str) -> Result<PathBuf, ServiceError> {
    let path = Path::new(argv0);
    if path.is_absolute() {
        return launcher(path);
    }
    if path.parent() != Some(Path::new("")) && path.parent() != Some(Path::new(".")) {
        return Err(ServiceError::Usage(
            "service install must not use a relative launcher path",
        ));
    }
    if let Some(paths) = env::var_os("PATH") {
        for directory in env::split_paths(&paths) {
            let candidate = directory.join(path);
            if let Ok(executable) = launcher(&candidate) {
                return Ok(executable);
            }
        }
    }
    Err(ServiceError::Usage(
        "installed service launcher is unavailable on PATH",
    ))
}

fn local_account(account: Option<&str>) -> Result<&str, ServiceError> {
    let name = account
        .filter(|name| !name.is_empty())
        .ok_or(ServiceError::Usage(
            "system service install requires --run-as NON_ROOT_USER",
        ))?;
    let bytes = name.as_bytes();
    if bytes.len() > 32
        || !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(ServiceError::Usage("--run-as must be a local account name"));
    }
    // id resolves the account through the host's account database, as pwd
    // does in Python. The executable path and option are fixed; no shell.
    let uid = Command::new("/usr/bin/id")
        .args(["-u", name])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| {
            std::str::from_utf8(&out.stdout)
                .ok()?
                .trim()
                .parse::<u32>()
                .ok()
        })
        .ok_or(ServiceError::Usage(
            "--run-as must name an existing local account",
        ))?;
    if uid == 0 {
        return Err(ServiceError::Usage(
            "system service install requires a non-root --run-as account",
        ));
    }
    Ok(name)
}

fn home() -> Result<PathBuf, ServiceError> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or(ServiceError::Usage(
            "HOME must be absolute for service install",
        ))
}

fn args<'a>(store: &'a Path, executable: &'a Path) -> Result<[&'a str; 9], ServiceError> {
    let invalid = ServiceError::Usage("service arguments must be non-empty printable paths");
    let values = [
        executable.to_str().ok_or(invalid)?,
        "--store",
        store.to_str().ok_or(ServiceError::Usage(
            "service arguments must be non-empty printable paths",
        ))?,
        "serve",
        "--host",
        "127.0.0.1",
        "--port",
        "8765",
        "--private-read",
    ];
    if values
        .iter()
        .any(|value| value.is_empty() || value.chars().any(|c| c < ' ' || c == '\u{7f}'))
    {
        return Err(ServiceError::Usage(
            "service arguments must be non-empty printable paths",
        ));
    }
    Ok(values)
}

fn systemd_arg(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('$', "$$")
            .replace('%', "%%")
    )
}

fn systemd(store: &Path, executable: &Path, account: Option<&str>) -> Result<String, ServiceError> {
    let command = args(store, executable)?.map(systemd_arg).join(" ");
    let user = account
        .map(|name| format!("User={name}\n"))
        .unwrap_or_default();
    let target = if account.is_some() {
        "multi-user.target"
    } else {
        "default.target"
    };
    Ok(format!("[Unit]\nDescription=Soulsteads Agent Skillstore private registry listener\nAfter=network.target\n\n[Service]\nType=simple\n{user}ExecStart={command}\nRestart=on-failure\nRestartSec=5s\nNoNewPrivileges=true\nPrivateTmp=true\n\n[Install]\nWantedBy={target}\n"))
}

fn launchd(store: &Path, executable: &Path, account: Option<&str>) -> Result<String, ServiceError> {
    let mut argv = String::new();
    for arg in args(store, executable)? {
        if arg.contains(['\u{fffe}', '\u{ffff}']) {
            return Err(ServiceError::Usage(
                "service arguments must be representable in a launchd plist",
            ));
        }
        let escaped = arg
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        argv.push_str(&format!("\t\t<string>{escaped}</string>\n"));
    }
    let user_name = account.map_or_else(String::new, |name| {
        // Only local_account's narrow username grammar reaches this renderer.
        format!("\t<key>UserName</key>\n\t<string>{name}</string>\n")
    });
    Ok(format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>KeepAlive</key>\n\t<dict>\n\t\t<key>SuccessfulExit</key>\n\t\t<false/>\n\t</dict>\n\t<key>Label</key>\n\t<string>{LAUNCHD_LABEL}</string>\n\t<key>ProgramArguments</key>\n\t<array>\n{argv}\t</array>\n\t<key>RunAtLoad</key>\n\t<true/>\n\t<key>Umask</key>\n\t<integer>63</integer>\n{user_name}</dict>\n</plist>\n"))
}

pub fn plan_install(
    store: Option<&Path>,
    scope: Scope,
    run_as: Option<&str>,
    executable: &Path,
    config_home: Option<&Path>,
) -> Result<ServicePlan, ServiceError> {
    let registry = store_path(store)?;
    let executable = launcher(executable)?;
    if scope == Scope::User && run_as.is_some() {
        return Err(ServiceError::Usage("--run-as is only valid with --system"));
    }
    let account = if scope == Scope::System {
        Some(local_account(run_as)?)
    } else {
        None
    };
    if cfg!(target_os = "macos") {
        let destination = if scope == Scope::System {
            PathBuf::from("/Library/LaunchDaemons")
        } else {
            home()?.join("Library/LaunchAgents")
        };
        return Ok(ServicePlan {
            path: destination.join(format!("{LAUNCHD_LABEL}.plist")),
            unit: launchd(&registry, &executable, account)?,
        });
    }
    if !cfg!(target_os = "linux") {
        return Err(ServiceError::Usage(
            "service install supports Linux and macOS only",
        ));
    }

    let directory = if scope == Scope::System {
        PathBuf::from("/etc/systemd/system")
    } else {
        let configured = config_home
            .filter(|path| !path.as_os_str().is_empty())
            .map(Path::to_owned)
            .or_else(|| env::var_os("XDG_CONFIG_HOME").map(PathBuf::from));
        let config = match configured {
            Some(path) => path,
            None => home()?.join(".config"),
        };
        if !config.is_absolute() {
            return Err(ServiceError::Usage(
                "XDG_CONFIG_HOME must be absolute for service install",
            ));
        }
        config.join("systemd/user")
    };
    Ok(ServicePlan {
        path: directory.join(UNIT_NAME),
        unit: systemd(&registry, &executable, account)?,
    })
}

fn destination_parent(path: &Path) -> Result<OwnedFd, ServiceError> {
    if !path.is_absolute() {
        return Err(ServiceError::Usage(
            "service unit destination must be absolute",
        ));
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut at = fs::open("/", flags, Mode::empty()).map_err(io_step("open installation root"))?;
    for part in path.components() {
        match part {
            Component::RootDir => {}
            Component::Normal(component) => {
                let next = fs::openat(&at, component, flags, Mode::empty());
                at = match next {
                    Ok(fd) => fd,
                    Err(Errno::NOENT) => {
                        match fs::mkdirat(&at, component, DIR) {
                            Ok(()) => {}
                            Err(Errno::EXIST) => {}
                            Err(error) => {
                                return Err(io_step("create service unit directory")(error))
                            }
                        }
                        let fd = fs::openat(&at, component, flags, Mode::empty())
                            .map_err(io_step("open newly created service unit directory"))?;
                        fs::fsync(&fd).map_err(io_step("sync new service unit directory"))?;
                        fs::fsync(&at).map_err(io_step("sync new directory parent"))?;
                        fd
                    }
                    Err(Errno::NOTDIR | Errno::LOOP) => return Err(ServiceError::Usage(
                        "service unit destination must not traverse symlinks or non-directories",
                    )),
                    Err(error) => return Err(io_step("open service unit directory")(error)),
                };
            }
            _ => {
                return Err(ServiceError::Usage(
                    "service unit destination must not traverse symlinks or non-directories",
                ))
            }
        }
    }
    Ok(at)
}

fn write_new(path: &Path, content: &str) -> Result<(), ServiceError> {
    let leaf = path
        .file_name()
        .ok_or(ServiceError::Usage("invalid service unit destination"))?;
    let parent = destination_parent(
        path.parent()
            .ok_or(ServiceError::Usage("invalid service unit destination"))?,
    )?;
    let mut nonce = [0; 16];
    File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut nonce))
        .map_err(|error| ServiceError::Io("generate temporary unit name", error))?;
    let suffix: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let stage = format!(".skillstore-{suffix}.tmp");
    let fd = fs::openat(
        &parent,
        stage.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        PRIVATE,
    )
    .map_err(io_step("create private temporary service unit"))?;
    let result = (|| {
        let stat = fs::fstat(&fd).map_err(io_step("inspect temporary service unit"))?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile || stat.st_nlink != 1 {
            return Err(ServiceError::Usage(
                "refusing non-regular service unit destination",
            ));
        }
        fs::fchmod(&fd, PRIVATE).map_err(io_step("set private service unit permissions"))?;
        let mut file = File::from(fd);
        file.write_all(content.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|error| ServiceError::Io("write and sync service unit", error))?;
        match fs::linkat(&parent, stage.as_str(), &parent, leaf, AtFlags::empty()) {
            Ok(()) => Ok(()),
            Err(Errno::EXIST) => Err(ServiceError::Usage(
                "service unit already exists; refusing to overwrite it",
            )),
            Err(error) => Err(io_step("publish service unit without replacement")(error)),
        }
    })();
    if let Err(error) = result {
        let _ = fs::unlinkat(&parent, stage.as_str(), AtFlags::empty());
        return Err(error);
    }
    let cleanup = fs::unlinkat(&parent, stage.as_str(), AtFlags::empty());
    let sync = fs::fsync(&parent);
    cleanup
        .and(sync)
        .map_err(|error| ServiceError::PublishedButNotSynced(error.into()))
}

pub fn install(
    store: Option<&Path>,
    scope: Scope,
    run_as: Option<&str>,
    executable: &Path,
    config_home: Option<&Path>,
    dry_run: bool,
) -> Result<ServicePlan, ServiceError> {
    let plan = plan_install(store, scope, run_as, executable, config_home)?;
    if !dry_run {
        let root = geteuid().as_raw() == 0;
        match scope {
            Scope::System if !root => {
                return Err(ServiceError::Usage(
                    "system service installation must be run as root",
                ))
            }
            Scope::User if root => {
                return Err(ServiceError::Usage(
                    "user service installation must not run as root",
                ))
            }
            _ => {}
        }
        write_new(&plan.path, &plan.unit)?;
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn synthetic_plans_match_python_bytes() {
        let store = Path::new("/tmp/store & $demo% \"v\"");
        let executable = Path::new("/tmp/soulsteads-router");
        assert_eq!(systemd(store, executable, None).unwrap(), "[Unit]\nDescription=Soulsteads Agent Skillstore private registry listener\nAfter=network.target\n\n[Service]\nType=simple\nExecStart=\"/tmp/soulsteads-router\" \"--store\" \"/tmp/store & $$demo%% \\\"v\\\"\" \"serve\" \"--host\" \"127.0.0.1\" \"--port\" \"8765\" \"--private-read\"\nRestart=on-failure\nRestartSec=5s\nNoNewPrivileges=true\nPrivateTmp=true\n\n[Install]\nWantedBy=default.target\n");
        assert_eq!(systemd(store, executable, Some("store-user")).unwrap(), "[Unit]\nDescription=Soulsteads Agent Skillstore private registry listener\nAfter=network.target\n\n[Service]\nType=simple\nUser=store-user\nExecStart=\"/tmp/soulsteads-router\" \"--store\" \"/tmp/store & $$demo%% \\\"v\\\"\" \"serve\" \"--host\" \"127.0.0.1\" \"--port\" \"8765\" \"--private-read\"\nRestart=on-failure\nRestartSec=5s\nNoNewPrivileges=true\nPrivateTmp=true\n\n[Install]\nWantedBy=multi-user.target\n");
        assert_eq!(launchd(store, executable, None).unwrap(), "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>KeepAlive</key>\n\t<dict>\n\t\t<key>SuccessfulExit</key>\n\t\t<false/>\n\t</dict>\n\t<key>Label</key>\n\t<string>org.soulsteads.skillstore</string>\n\t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>/tmp/soulsteads-router</string>\n\t\t<string>--store</string>\n\t\t<string>/tmp/store &amp; $demo% \"v\"</string>\n\t\t<string>serve</string>\n\t\t<string>--host</string>\n\t\t<string>127.0.0.1</string>\n\t\t<string>--port</string>\n\t\t<string>8765</string>\n\t\t<string>--private-read</string>\n\t</array>\n\t<key>RunAtLoad</key>\n\t<true/>\n\t<key>Umask</key>\n\t<integer>63</integer>\n</dict>\n</plist>\n");
    }

    #[test]
    fn writes_only_new_private_unit_and_refuses_symlink_destinations() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = stdfs::canonicalize(tmp.path()).unwrap();
        let parent = anchor.join("safe/units");
        let unit = parent.join(UNIT_NAME);
        write_new(&unit, "first").unwrap();
        assert_eq!(stdfs::read_to_string(&unit).unwrap(), "first");
        assert_eq!(
            stdfs::metadata(&unit).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(write_new(&unit, "second").is_err());
        let link = parent.join("unit-link");
        symlink(&unit, &link).unwrap();
        assert!(write_new(&link, "second").is_err());
        assert_eq!(stdfs::read_to_string(&unit).unwrap(), "first");
        let alias = anchor.join("alias");
        symlink(&parent, &alias).unwrap();
        assert!(write_new(&alias.join("different"), "second").is_err());
        assert!(!parent.join("different").exists());
        assert_eq!(stdfs::read_dir(&parent).unwrap().count(), 2);
    }

    #[test]
    fn dryrun_never_creates_config_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("missing-config");
        let executable = std::env::current_exe().unwrap();
        let plan = install(
            Some(tmp.path()),
            Scope::User,
            None,
            &executable,
            Some(&config),
            true,
        )
        .unwrap();
        assert!(plan.unit.contains("--private-read"));
        assert!(!config.exists());
        assert!(install(
            Some(tmp.path()),
            Scope::User,
            Some("operator"),
            &executable,
            Some(&config),
            true
        )
        .is_err());
    }
}
