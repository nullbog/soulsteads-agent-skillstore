//! Native candidate CLI. Python keeps the released command names until all
//! command families meet the parity gate.

use serde_json::{json, Value};
use skillstore_port::{
    package, package_tree,
    registry::{Registry, RegistryError},
    validation,
};
use std::{collections::BTreeMap, env, process::ExitCode};

const HELP: &str = "Skillstore Rust candidate (local catalog and managed targets)
Usage: skillstore-rust [--store PATH] [--actor NAME] [--kind human|agent|service] COMMAND
Local: init, validate, search, inspect, submit, review, withdraw, audit, verify, diff, proposals, proposal-diff
Targets: target, install, preview, status, rollback, uninstall, session-begin, session-end
Registry access: serve, token, revoke, mcp, tracked.
Operations: service, migrate-state, submit-git, git-status, backup-hermes, restore-hermes, tracking.
Hermes backup: backup-hermes --profile-root PATH (--output FILE | --if-changed-to DIRECTORY).
Initial private Hermes backup: tracked bootstrap-hermes (reads a scoped connector request from stdin).
Profile change submission: auto-sync (reads a scoped reconciler request from stdin).
The Rust candidate does not replace the released Python CLI.";

#[derive(Debug)]
struct Failure {
    code: &'static str,
    status: u8,
    message: String,
    report: Option<Value>,
    current_revision: Option<i64>,
}
impl Failure {
    fn new(code: &'static str, status: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            status,
            message: message.into(),
            report: None,
            current_revision: None,
        }
    }
    fn usage(message: impl Into<String>) -> Self {
        Self::new("usage_error", 64, message)
    }
    fn syntax(message: impl Into<String>) -> Self {
        Self::new("cli_syntax", 2, message)
    }
    fn io(error: impl std::fmt::Display) -> Self {
        Self::new("io_or_data_error", 1, error.to_string())
    }
    fn validation(message: impl Into<String>, report: Value, is_usage: bool) -> Self {
        let mut set = if is_usage {
            Self::usage(message)
        } else {
            Self::new("validation_failed", 2, message)
        };
        set.report = Some(report);
        set
    }
    fn payload(&self) -> Value {
        let mut value = json!({"ok": false, "error": self.code, "message": self.message});
        if let Some(report) = &self.report {
            value["report"] = report.clone();
        }
        if let Some(revision) = self.current_revision {
            value["current_revision"] = json!(revision);
        }
        value
    }
}
type Result<T> = std::result::Result<T, Failure>;

impl From<skillstore_port::remote_client::RemoteError> for Failure {
    fn from(err: skillstore_port::remote_client::RemoteError) -> Self {
        let (code, status) = match err.code.as_str() {
            "usage_error" => ("usage_error", 64),
            "permission_denied" => ("permission_denied", 6),
            "not_found" => ("not_found", 7),
            "conflict" => ("conflict", 3),
            "not_reviewed" => ("not_reviewed", 5),
            "validation_failed" => ("validation_failed", 2),
            "integrity_error" => ("integrity_error", 4),
            _ => ("error", 1),
        };
        let mut result = Self::new(code, status, err.message);
        result.report = err.details.get("report").cloned();
        // This field lets tracked clients refresh after a stale save. Only
        // propagate the known typed detail, not arbitrary server error fields.
        if code == "conflict" {
            result.current_revision = err
                .details
                .get("current_revision")
                .and_then(Value::as_i64)
                .filter(|revision| *revision >= 0);
        }
        result
    }
}

impl From<RegistryError> for Failure {
    fn from(err: RegistryError) -> Self {
        match err {
            RegistryError::InvalidName | RegistryError::InvalidVersion => {
                Self::usage(err.to_string())
            }
            RegistryError::NotFound(_) | RegistryError::LookupNotFound(_) => {
                Self::new("not_found", 7, err.to_string())
            }
            RegistryError::Busy | RegistryError::PendingTransaction => {
                Self::new("conflict", 3, err.to_string())
            }
            RegistryError::NoReviewedRelease => Self::new("not_reviewed", 5, err.to_string()),
            RegistryError::Package(_) => Self::new("integrity_error", 4, err.to_string()),
            _ => Self::io(err),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl From<skillstore_port::submission::PrepareError> for Failure {
    fn from(err: skillstore_port::submission::PrepareError) -> Self {
        use skillstore_port::{review_policy::ReviewError as R, submission::PrepareError as P};
        let msg = err.to_string();
        match err {
            P::BadPackage(_) => Self::new("validation_failed", 2, msg),
            P::NotFound(_) => Self::new("not_found", 7, msg),
            P::Proposal(cause) => {
                use skillstore_port::proposal_policy::ProposalError as P2;
                match *cause {
                    P2::Permission(_) => Self::new("permission_denied", 6, msg),
                    P2::Conflict(_) => Self::new("conflict", 3, msg),
                    P2::Integrity(_) => Self::new("integrity_error", 4, msg),
                    P2::NotReviewed(_) => Self::new("not_reviewed", 5, msg),
                    P2::Package { .. } => Self::new("validation_failed", 2, msg),
                    P2::Validation { report, .. } => Self::validation(msg, json!(report), false),
                    _ => Self::usage(msg),
                }
            }
            P::InvalidPackage(report) => Self::validation(msg, json!(report), false),
            P::Review(cause) => match *cause {
                R::Usage(_) => Self::usage(msg),
                R::Conflict(_) => Self::new("conflict", 3, msg),
                R::Permission(_) => Self::new("permission_denied", 6, msg),
                R::Integrity(_) => Self::new("integrity_error", 4, msg),
                R::Validation(report) => Self::validation(msg, json!(report), false),
                _ => Self::io(msg),
            },
            P::Refused(reason)
                if reason.starts_with("invalid") || reason.ends_with("admission limits") =>
            {
                Self::usage(msg)
            }
            P::Refused(_) => Self::new("conflict", 3, msg),
            P::Intent(_) | P::Audit(_) | P::Metadata(_) => Self::new("integrity_error", 4, msg),
            _ => Self::io(msg),
        }
    }
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
impl From<skillstore_port::managed_install::ManagedError> for Failure {
    fn from(err: skillstore_port::managed_install::ManagedError) -> Self {
        use skillstore_port::managed_install::ManagedError as M;
        let msg = err.to_string();
        match err {
            M::Registry(inner) => inner.into(),
            M::Remote(inner) => (*inner).into(),
            M::Package(_) => Self::new("integrity_error", 4, msg),
            M::Message(_) if msg == "invalid skill name" => Self::usage(msg),
            M::Message(_)
                if msg.starts_with("installation requires")
                    || msg.starts_with("release changed") =>
            {
                Self::new("not_reviewed", 5, msg)
            }
            M::Message(_)
                if matches!(
                    msg.as_str(),
                    "session is not registered"
                        | "skill is not installed"
                        | "skill has no local installation history"
                        | "version is not in local recovery history"
                ) =>
            {
                Self::new("not_found", 7, msg)
            }
            M::Message(_) | M::Layout(_) => Self::new("conflict", 3, msg),
            _ => Self::io(msg),
        }
    }
}

#[derive(Default)]
struct Options {
    values: BTreeMap<String, Vec<String>>,
    positionals: Vec<String>,
}
impl Options {
    fn get(&self, name: &str) -> Option<&str> {
        self.values
            .get(name)
            .and_then(|values| values.last())
            .map(String::as_str)
    }
    fn require(&self, name: &str) -> Result<&str> {
        self.get(name)
            .ok_or_else(|| Failure::usage(format!("--{name} is required")))
    }
    fn parse(args: &[String], valued: &[&str], toggles: &[&str]) -> Result<Self> {
        let mut result = Self::default();
        let mut idx = 0;
        let mut positional_only = false;
        while idx < args.len() {
            let raw = &args[idx];
            idx += 1;
            if raw == "--" && !positional_only {
                positional_only = true;
                continue;
            }
            if !positional_only {
                if let Some(option) = raw.strip_prefix("--") {
                    let (key, inline) = option
                        .split_once('=')
                        .map_or((option, None), |(key, value)| (key, Some(value)));
                    let value = if valued.contains(&key) {
                        if let Some(value) = inline {
                            value.to_owned()
                        } else {
                            let v = args
                                .get(idx)
                                .filter(|arg| !arg.starts_with("--"))
                                .ok_or_else(|| {
                                    Failure::syntax(format!(
                                        "argument --{key}: expected one argument"
                                    ))
                                })?;
                            idx += 1;
                            v.to_owned()
                        }
                    } else if toggles.contains(&key) && inline.is_none() {
                        "true".into()
                    } else {
                        return Err(Failure::syntax(format!("unrecognized arguments: {raw}")));
                    };
                    result.values.entry(key.into()).or_default().push(value);
                    continue;
                }
            }
            result.positionals.push(raw.clone());
        }
        Ok(result)
    }
    fn arity(&self, minimum: usize, maximum: usize) -> Result<()> {
        if (minimum..=maximum).contains(&self.positionals.len()) {
            Ok(())
        } else {
            Err(Failure::syntax("incorrect number of positional arguments"))
        }
    }
}
struct Global {
    store: Option<String>,
    actor: String,
    specified_actor: Option<String>,
    kind: String,
}
impl Global {
    fn store(&self) -> Result<&str> {
        let path = self
            .store
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                Failure::usage("no store given: pass --store PATH|URL or set SKILLSTORE_STORE")
            })?;
        if path.starts_with("http://") || path.starts_with("https://") {
            return Err(Failure::usage(
                "this command requires a local registry directory",
            ));
        }
        Ok(path)
    }
    fn remote(&self) -> Result<Option<skillstore_port::remote_client::RemoteClient>> {
        let Some(url) = self
            .store
            .as_deref()
            .filter(|p| p.starts_with("http://") || p.starts_with("https://"))
        else {
            return Ok(None);
        };
        let token = env::var("SKILLSTORE_TOKEN").ok();
        Ok(Some(skillstore_port::remote_client::RemoteClient::new(
            url,
            token.as_deref(),
        )?))
    }
    fn registry(&self) -> Result<Registry> {
        let path = std::path::Path::new(self.store()?);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            return skillstore_port::recovery::open(path).map_err(|err| match err {
                skillstore_port::recovery::ReopenError::Registry(error) => error.into(),
                skillstore_port::recovery::ReopenError::Recovery(error) => error.into(),
            });
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        Ok(Registry::open(path)?)
    }
}

fn parse_global(args: &[String]) -> Result<(Global, &str, &[String])> {
    let mut idx = 0;
    let mut values = Vec::new();
    while let Some(token) = args.get(idx).filter(|a| a.starts_with("--")) {
        values.push(token.clone());
        idx += 1;
        if !token.contains('=') {
            values.push(
                args.get(idx)
                    .ok_or_else(|| {
                        Failure::syntax(format!("argument {token}: expected one argument"))
                    })?
                    .clone(),
            );
            idx += 1;
        }
    }
    let opts = Options::parse(&values, &["store", "actor", "kind"], &[])?;
    let cmd = args
        .get(idx)
        .ok_or_else(|| Failure::syntax("a command is required"))?;
    let kind = opts.get("kind").unwrap_or("human").to_owned();
    if !matches!(kind.as_str(), "human" | "agent" | "service") {
        return Err(Failure::syntax(format!(
            "argument --kind: invalid choice: {kind:?} (choose from human, agent, service)"
        )));
    }
    let specified_actor = opts
        .get("actor")
        .map(str::to_owned)
        .or_else(|| env::var("SKILLSTORE_ACTOR").ok())
        .filter(|s| !s.is_empty());
    let actor = specified_actor
        .clone()
        .or_else(|| env::var("USER").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "unknown".into());
    Ok((
        Global {
            store: opts
                .get("store")
                .map(str::to_owned)
                .or_else(|| env::var("SKILLSTORE_STORE").ok()),
            actor,
            specified_actor,
            kind,
        },
        cmd,
        &args[idx + 1..],
    ))
}

fn read_cli_tree(path: &str) -> Result<package::Tree> {
    use package_tree::TreeError;
    package_tree::read_tree(path).map_err(|error| {
        let message = match error {
            TreeError::Io(ref io)
                if matches!(
                    io.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                format!("{path} is not a directory")
            }
            TreeError::Invalid(reason) => reason,
            other => return Failure::io(other),
        };
        let report = json!({"ok": false, "errors": [&message], "warnings": []});
        Failure::validation(message, report, false)
    })
}

fn command(global: &Global, cmd: &str, args: &[String]) -> Result<Value> {
    if matches!(
        cmd,
        "search" | "inspect" | "audit" | "verify" | "diff" | "proposals" | "proposal-diff"
    ) {
        if let Some(remote) = global.remote()? {
            let (flags, min, max): (&[&str], usize, usize) = match cmd {
                "inspect" => (&["version"], 1, 1),
                "proposals" => (&["name"], 0, 0),
                "search" => (&[], 0, 1),
                "diff" => (&[], 3, 3),
                "proposal-diff" => (&[], 1, 1),
                _ => (&[], 0, 0),
            };
            let opts = Options::parse(args, flags, &[])?;
            opts.arity(min, max)?;
            let p = &opts.positionals;
            let (method, params) = match cmd {
                "search" => ("list_skills", json!({"query":p.first()})),
                "inspect" if opts.get("version").is_some() => (
                    "release",
                    json!({"name":p[0],"version":opts.get("version")}),
                ),
                "inspect" => ("skill_info", json!({"name":p[0]})),
                "diff" => (
                    "diff",
                    json!({"name":p[0],"from_version":p[1],"to_version":p[2]}),
                ),
                "proposal-diff" => ("proposal_diff", json!({"proposal_id":p[0]})),
                "proposals" => ("list_proposals", json!({"skill":opts.get("name")})),
                "audit" => ("audit", json!({})),
                "verify" => ("verify", json!({})),
                _ => unreachable!(),
            };
            let result = remote.call(method, params)?;
            if cmd == "verify" && result["ok"] != true {
                return Err(Failure::validation(
                    "store integrity check failed",
                    result,
                    true,
                ));
            }
            return Ok(result);
        }
    }
    match cmd {
        "target" => {
            let opts = Options::parse(args, &["harness", "scope", "root"], &[])?;
            opts.arity(0, 0)?;
            let plan = skillstore_port::targets::plan_target(
                opts.require("harness")?,
                opts.require("scope")?,
                opts.require("root")?,
            )
            .map_err(|e| Failure::usage(e.to_string()))?;
            Ok(json!(plan))
        }
        "validate" => {
            let opts = Options::parse(args, &[], &[])?;
            opts.arity(1, 1)?;
            let tree = read_cli_tree(&opts.positionals[0])?;
            // The Python directory reader visits files in each directory
            // before recursing into its sorted children. Keep the same
            // user-visible warning order without changing archive ordering.
            let mut ordered: Vec<_> = tree.iter().collect();
            let parent = |path: &String| path.rfind('/').unwrap_or(0);
            ordered.sort_unstable_by(|(left, _), (right, _)| {
                left[..parent(left)]
                    .split('/')
                    .cmp(right[..parent(right)].split('/'))
                    .then_with(|| left.cmp(right))
            });
            let report = validation::validate(
                ordered
                    .into_iter()
                    .map(|(path, file)| (path.as_str(), file)),
                None,
            );
            if !report.ok {
                return Err(Failure::validation(
                    "package validation failed",
                    json!(report),
                    true,
                ));
            }
            Ok(json!(report))
        }
        "search" => {
            let opts = Options::parse(args, &[], &[])?;
            opts.arity(0, 1)?;
            Ok(json!(global.registry()?.list_skills(
                opts.positionals.first().map(String::as_str),
                false
            )?))
        }
        "inspect" => {
            let opts = Options::parse(args, &["version"], &[])?;
            opts.arity(1, 1)?;
            let registry = global.registry()?;
            if let Some(version) = opts.get("version") {
                Ok(registry.release(&opts.positionals[0], version)?)
            } else {
                Ok(registry.skill_info(&opts.positionals[0])?)
            }
        }
        "diff" => {
            let opts = Options::parse(args, &[], &[])?;
            opts.arity(3, 3)?;
            let p = &opts.positionals;
            let mut report = json!(global.registry()?.diff(&p[0], &p[1], &p[2])?);
            report["name"] = json!(p[0]);
            report["from"] = json!(p[1]);
            report["to"] = json!(p[2]);
            Ok(report)
        }
        "verify" => {
            let opts = Options::parse(args, &[], &[])?;
            opts.arity(0, 0)?;
            let report = global.registry()?.verify()?;
            if report["ok"] != true {
                return Err(Failure::validation(
                    "store integrity check failed",
                    report,
                    true,
                ));
            }
            Ok(report)
        }
        "proposals" => {
            let opts = Options::parse(args, &["name"], &[])?;
            opts.arity(0, 0)?;
            Ok(json!(global.registry()?.proposals(opts.get("name"))?))
        }
        "proposal-diff" => {
            let opts = Options::parse(args, &[], &[])?;
            opts.arity(1, 1)?;
            Ok(global.registry()?.proposal_diff(&opts.positionals[0])?)
        }
        "audit" => {
            let opts = Options::parse(args, &[], &[])?;
            opts.arity(0, 0)?;
            Ok(json!(global.registry()?.audit(50)?))
        }
        "init" | "submit" | "review" | "withdraw" | "propose" | "decide" | "install"
        | "preview" | "rollback" | "status" | "uninstall" | "session-begin" | "session-end"
        | "migrate-state" => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            return linux_command(global, cmd, args);
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            Err(Failure::usage(
                "this candidate command currently requires Linux or macOS",
            ))
        }
        _ => Err(Failure::syntax(format!("unknown command: {cmd}"))),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn linux_command(global: &Global, cmd: &str, args: &[String]) -> Result<Value> {
    use skillstore_port::{init, init_cli, managed_install, migrate_state, submission};
    let (valued, toggles, n): (&[&str], &[&str], usize) = match cmd {
        "init" => (&["reviewer"], &[], 1),
        "submit" => (&["source", "revision", "changelog"], &[], 2),
        "review" => (&["note"], &[], 3),
        "withdraw" => (&["reason"], &[], 2),
        "propose" => (&["base-version", "rationale"], &[], 2),
        "decide" => (&["version", "note"], &[], 2),
        "install" => (&["target", "version", "harness", "scope", "root"], &[], 1),
        "preview" => (
            &["target", "version", "harness", "scope", "root"],
            &["no-recover"],
            1,
        ),
        "status" => (&["target", "harness", "scope", "root"], &["no-recover"], 0),
        "rollback" => (&["target", "harness", "scope", "root"], &[], 2),
        "migrate-state" => (&["target", "harness", "scope", "root"], &[], 0),
        "uninstall" | "session-begin" | "session-end" => {
            (&["target", "harness", "scope", "root"], &[], 1)
        }
        _ => return Err(Failure::usage("unsupported command")),
    };
    let opts = Options::parse(args, valued, toggles)?;
    opts.arity(n, n)?;
    let p = &opts.positionals;
    let target = || -> Result<String> {
        match (opts.get("target"), opts.get("harness")) {
            (Some(path), None) if opts.get("scope").is_none() && opts.get("root").is_none() => {
                Ok(path.into())
            }
            (None, Some(harness)) => {
                let plan = skillstore_port::targets::plan_target(
                    harness,
                    opts.require("scope")?,
                    opts.require("root")?,
                )
                .map_err(|e| Failure::usage(e.to_string()))?;
                if !plan.managed_install {
                    return Err(Failure::usage("this named target is advisory only"));
                }
                Ok(plan.target)
            }
            _ => Err(Failure::usage("pass exactly one of --target or --harness")),
        }
    };
    if matches!(
        cmd,
        "submit" | "review" | "withdraw" | "propose" | "decide" | "install" | "preview"
    ) {
        if let Some(remote) = global.remote()? {
            let (method, params) = match cmd {
                "install" => {
                    return Ok(managed_install::install_remote(
                        target()?,
                        &remote,
                        &p[0],
                        opts.get("version"),
                    )?)
                }
                "preview" => {
                    return Ok(managed_install::preview_remote(
                        target()?,
                        &remote,
                        &p[0],
                        opts.get("version"),
                        opts.get("no-recover").is_none(),
                    )?)
                }
                "review" => (
                    "review",
                    json!({"name":p[0],"version":p[1],"decision":p[2],"note":opts.require("note")?}),
                ),
                "withdraw" => (
                    "withdraw",
                    json!({"name":p[0],"version":p[1],"reason":opts.require("reason")?}),
                ),
                "decide" => (
                    "decide_proposal",
                    json!({"proposal_id":p[0],"decision":p[1],"version":opts.get("version"),"note":opts.require("note")?}),
                ),
                "submit" | "propose" => {
                    let path = if cmd == "submit" { &p[0] } else { &p[1] };
                    let tree = read_cli_tree(path)?;
                    let blob = package::pack(&tree).map_err(Failure::io)?;
                    let package_b64 = skillstore_port::remote_client::encode_package(&blob);
                    if cmd == "submit" {
                        (
                            "submit",
                            json!({"package_b64":package_b64,"version":p[1],
                             "source":{"type":"source","uri":opts.require("source")?,"revision":opts.require("revision")?},
                             "changelog":opts.get("changelog").unwrap_or("")}),
                        )
                    } else {
                        (
                            "propose",
                            json!({"package_b64":package_b64,"skill":p[0],
                            "base_version":opts.require("base-version")?,"rationale":opts.require("rationale")?}),
                        )
                    }
                }
                _ => unreachable!(),
            };
            return Ok(remote.call(method, params)?);
        }
    }
    if matches!(
        cmd,
        "submit" | "review" | "withdraw" | "propose" | "decide" | "install" | "preview"
    ) {
        // Match the supported CLI's normal local-registry open and recovery.
        // The low-level Registry reader itself remains strictly read-only.
        global.registry()?;
    }
    match cmd {
        "init" => {
            let reviewers = opts.values.get("reviewer").ok_or_else(|| {
                Failure::syntax("the following arguments are required: --reviewer")
            })?;
            let mut config = init_cli::init(&p[0], reviewers, &global.actor, &global.kind)
                .map_err(|err| match err {
                    init::InitError::AlreadyExists | init::InitError::UnsafeParent => {
                        Failure::new("conflict", 3, err.to_string())
                    }
                    _ => Failure::io(err),
                })?;
            config["location"] = json!(std::fs::canonicalize(&p[0]).map_err(Failure::io)?);
            config["skills"] = json!(0);
            config["server_version"] = json!(env!("CARGO_PKG_VERSION"));
            Ok(config)
        }
        "submit" => {
            let root = global.store()?;
            let source = json!({"type": "source", "uri": opts.require("source")?, "revision": opts.require("revision")?});
            let tree = read_cli_tree(&p[0])?;
            let archive = package::pack(&tree).map_err(Failure::io)?;
            Ok(submission::submit_local(
                root,
                &archive,
                &p[1],
                &global.actor,
                &global.kind,
                source,
                opts.get("changelog").unwrap_or(""),
            )?)
        }
        "review" => Ok(submission::decide(
            global.store()?,
            &p[0],
            &p[1],
            &global.actor,
            &global.kind,
            &p[2],
            opts.require("note")?,
        )?),
        "withdraw" => Ok(submission::decide(
            global.store()?,
            &p[0],
            &p[1],
            &global.actor,
            &global.kind,
            "withdraw",
            opts.require("reason")?,
        )?),
        "propose" => {
            let tree = read_cli_tree(&p[1])?;
            let archive = package::pack(&tree).map_err(Failure::io)?;
            let actor = json!({"actor": global.actor,"kind":global.kind,"authenticated":false});
            Ok(skillstore_port::proposal_store::propose(
                std::path::Path::new(global.store()?),
                &p[0],
                opts.require("base-version")?,
                &actor,
                opts.require("rationale")?,
                &archive,
                None,
            )?)
        }
        "decide" => {
            let actor = json!({"actor": global.actor,"kind":global.kind,"authenticated":false});
            Ok(skillstore_port::proposal_store::decide(
                std::path::Path::new(global.store()?),
                &p[0],
                &p[1],
                opts.get("version"),
                &actor,
                opts.require("note")?,
                None,
            )?)
        }
        "install" => Ok(managed_install::install(
            target()?,
            global.store()?,
            &p[0],
            opts.get("version"),
        )?),
        "preview" => Ok(managed_install::preview(
            target()?,
            global.store()?,
            &p[0],
            opts.get("version"),
            opts.get("no-recover").is_none(),
        )?),
        "status" => Ok(managed_install::status(
            target()?,
            opts.get("no-recover").is_none(),
        )?),
        "rollback" => Ok(managed_install::rollback(target()?, &p[0], &p[1])?),
        "uninstall" => Ok(managed_install::uninstall(target()?, &p[0])?),
        "session-begin" => Ok(managed_install::session_begin(target()?, &p[0])?),
        "session-end" => Ok(managed_install::session_end(target()?, &p[0])?),
        "migrate-state" => {
            use migrate_state::MigrationError as E;
            let report = migrate_state::migrate_state(target()?).map_err(|error| {
                let detail = error.to_string();
                match error {
                    E::NoState => Failure::new("not_found", 7, detail),
                    E::InvalidTarget => Failure::usage(detail),
                    E::Io(..) | E::PublishedButNotSynced(_) => Failure::io(detail),
                    _ => Failure::new("conflict", 3, detail),
                }
            })?;
            Ok(json!(report))
        }
        _ => Err(Failure::usage("unsupported command")),
    }
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn listen_port(raw: &str) -> Result<u16> {
    let value = raw
        .parse::<i64>()
        .map_err(|_| Failure::syntax(format!("argument --port: invalid int value: {raw:?}")))?;
    u16::try_from(value).map_err(|_| Failure::usage("port must be between 0 and 65535"))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn native_special(global: &Global, cmd: &str, args: &[String]) -> Result<Option<Value>> {
    use skillstore_port::{access_tokens, mcp_local, native_service};
    match cmd {
        "serve" => {
            let options = Options::parse(args, &["host", "port"], &["private-read"])?;
            options.arity(0, 0)?;
            let port = listen_port(options.get("port").unwrap_or("8765"))?;
            let name = options.get("host").unwrap_or("127.0.0.1");
            let host = if name.eq_ignore_ascii_case("localhost") {
                std::net::Ipv4Addr::LOCALHOST.into()
            } else {
                name.parse::<std::net::IpAddr>()
                    .map_err(|_| Failure::usage("host must be an IP address or localhost"))?
            };
            if !host.is_loopback() && options.get("private-read").is_none() {
                return Err(Failure::usage(
                    "non-loopback Skillstore HTTP requires --private-read",
                ));
            }
            native_service::serve(
                global.store()?,
                (host, port).into(),
                options.get("private-read").is_some(),
            )
            .map_err(Failure::io)?;
            Ok(None)
        }
        "serve-mcp" => {
            let options = Options::parse(args, &["port"], &["skills"])?;
            options.arity(0, 0)?;
            let port = listen_port(options.get("port").unwrap_or("8766"))?;
            native_service::serve_mcp(global.store()?, port, options.get("skills").is_some())
                .map_err(Failure::io)?;
            Ok(None)
        }
        "submit-git" | "git-status" => {
            use skillstore_port::git_source;
            let opts = Options::parse(
                args,
                &[
                    "repo",
                    "git-remote",
                    "revision",
                    "source",
                    "version",
                    "changelog",
                ],
                &[],
            )?;
            opts.arity(
                if cmd == "submit-git" { 2 } else { 1 },
                if cmd == "submit-git" { 2 } else { 1 },
            )?;
            let (repo, remote) = if opts.get("repo").is_some() || opts.get("git-remote").is_some() {
                (
                    opts.get("repo").map(str::to_owned),
                    opts.get("git-remote").map(str::to_owned),
                )
            } else {
                (
                    env::var("SKILLSTORE_GIT_REPO")
                        .ok()
                        .filter(|s| !s.is_empty()),
                    env::var("SKILLSTORE_GIT_REMOTE")
                        .ok()
                        .filter(|s| !s.is_empty()),
                )
            };
            let repo = repo.as_deref().map(std::path::Path::new);
            let revision = opts.get("revision").unwrap_or("HEAD");
            let version = if cmd == "submit-git" {
                &opts.positionals[1]
            } else {
                opts.require("version")?
            };
            skillstore_port::version::Version::parse(version)
                .map_err(|e| Failure::usage(e.to_string()))?;
            let remote_store = global.remote()?;
            let convert = |e: git_source::GitSourceError| {
                let (code, status) = match e.code {
                    "validation_failed" => ("validation_failed", 2),
                    "conflict" => ("conflict", 3),
                    "integrity_error" => ("integrity_error", 4),
                    "not_found" => ("not_found", 7),
                    "usage_error" => ("usage_error", 64),
                    _ => ("io_or_data_error", 1),
                };
                let mut result = Failure::new(code, status, e.message);
                result.report = e.details.get("report").cloned();
                result
            };
            if cmd == "submit-git" {
                let uri = opts.get("source").map(str::to_owned).or_else(|| {
                    remote
                        .is_none()
                        .then(|| env::var("SKILLSTORE_GIT_SOURCE").ok())
                        .flatten()
                });
                let (tree, source) = git_source::git_files(
                    repo,
                    &opts.positionals[0],
                    revision,
                    uri.as_deref(),
                    remote.as_deref(),
                    None,
                )
                .map_err(convert)?;
                let bytes = package::pack(&tree).map_err(Failure::io)?;
                let changelog = opts.get("changelog").unwrap_or("");
                if let Some(remote_store) = remote_store {
                    let bundle = skillstore_port::remote_client::encode_package(&bytes);
                    Ok(Some(remote_store.call("submit", json!({"package_b64":bundle,"version":version,"source":source,"changelog":changelog}))?))
                } else {
                    global.registry()?;
                    Ok(Some(skillstore_port::submission::submit_local(
                        global.store()?,
                        &bytes,
                        version,
                        &global.actor,
                        &global.kind,
                        source,
                        changelog,
                    )?))
                }
            } else {
                let name = &opts.positionals[0];
                let record = if let Some(remote_store) = remote_store {
                    remote_store.call("release", json!({"name": name, "version": version}))?
                } else {
                    global.registry()?.release(name, version)?
                };
                let old = &record["provenance"]["source"];
                if old["type"] != "git"
                    || ["uri", "path", "revision"]
                        .iter()
                        .any(|key| !old[*key].is_string())
                {
                    return Err(Failure::usage(
                        "this version was not submitted from a tracked Git source",
                    ));
                }
                let uri = old["uri"].as_str().expect("verified URI");
                if remote.as_deref().is_some_and(|value| value != uri) {
                    return Err(Failure::usage(
                        "--git-remote must match the Git source recorded for this version",
                    ));
                }
                let (tree, source) = git_source::git_files(
                    repo,
                    old["path"].as_str().expect("verified Git path"),
                    revision,
                    if remote.is_some() { None } else { Some(uri) },
                    remote.as_deref(),
                    Some(name),
                )
                .map_err(convert)?;
                let digest = package::tree_digest(&tree);
                Ok(Some(
                    json!({"name":name,"version":version,"path":source["path"],
                    "recorded_revision":old["revision"],"revision":source["revision"],
                    "recorded_digest":record["digest"],"digest":digest,"content_changed":record["digest"] != digest }),
                ))
            }
        }
        "tracked" => {
            use base64::{engine::general_purpose::STANDARD, Engine};
            use std::{io::Write, os::unix::fs::OpenOptionsExt};
            let subgroup = args
                .first()
                .ok_or_else(|| Failure::usage("tracked requires a subcommand"))?;
            let remote = global.remote()?.ok_or_else(|| {
                Failure::usage(
                    "tracked commands require an HTTP registry and a Skillstore bearer token",
                )
            })?;
            if env::var("SKILLSTORE_TOKEN")
                .ok()
                .is_none_or(|token| token.is_empty())
            {
                return Err(Failure::usage(
                    "tracked commands require an HTTP registry and a Skillstore bearer token",
                ));
            }
            let (flags, count): (&[&str], usize) = match subgroup.as_str() {
                "owners" => (&["after-owner"], 0),
                "list" => (&["owner", "after-name"], 0),
                "history" => (&["owner", "before-revision"], 1),
                "save" => (&["owner", "expected-revision"], 1),
                "get" => (&["owner"], 3),
                "submit" => (&["owner"], 3),
                "reviews" => (&["after-id"], 0),
                "review-get" => (&[], 2),
                "decide" => (&["note"], 2),
                _ => return Err(Failure::usage("unknown tracked subcommand")),
            };
            let opts = Options::parse(&args[1..], flags, &[])?;
            opts.arity(count, count)?;
            let p = &opts.positionals;
            let parse_num = |s: &str| {
                s.parse::<i64>()
                    .map_err(|_| Failure::usage("invalid revision number"))
            };
            let (method, params, output) = match subgroup.as_str() {
                "owners" => (
                    "tracked_owners",
                    json!({"after_owner":opts.get("after-owner")}),
                    None,
                ),
                "list" => (
                    "tracked_list",
                    json!({"owner":opts.get("owner"),"after_name":opts.get("after-name")}),
                    None,
                ),
                "history" => (
                    "tracked_history",
                    json!({"owner":opts.get("owner"),"name":p[0],
                    "before_revision":opts.get("before-revision").map(parse_num).transpose()?}),
                    None,
                ),
                "save" => {
                    let tree = read_cli_tree(&p[0])?;
                    let archive = package::pack(&tree).map_err(Failure::io)?;
                    let encoded = skillstore_port::remote_client::encode_package(&archive);
                    (
                        "tracked_save",
                        json!({"owner":opts.get("owner"),"package_b64":encoded,
                        "expected_revision":parse_num(opts.require("expected-revision")?)?}),
                        None,
                    )
                }
                "get" => (
                    "tracked_package",
                    json!({"owner":opts.get("owner"),"name":p[0],"revision":parse_num(&p[1])?}),
                    Some(&p[2]),
                ),
                "submit" => (
                    "tracked_submit",
                    json!({"owner":opts.get("owner"),"name":p[0],"revision":parse_num(&p[1])?,"version":p[2]}),
                    None,
                ),
                "reviews" => (
                    "tracked_reviews",
                    json!({"after_id":opts.get("after-id")}),
                    None,
                ),
                "review-get" => ("tracked_review_package", json!({"id":p[0]}), Some(&p[1])),
                "decide" => (
                    "tracked_decide",
                    json!({"id":p[0],"decision":p[1],"note":opts.get("note").unwrap_or("")}),
                    None,
                ),
                _ => unreachable!(),
            };
            let result = remote.call(method, params)?;
            if let Some(output) = output {
                let text = result["package_b64"]
                    .as_str()
                    .ok_or_else(|| Failure::io("registry did not return a package"))?;
                let bytes = STANDARD.decode(text).map_err(Failure::io)?;
                let mut file = std::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(output)
                    .map_err(Failure::io)?;
                file.write_all(&bytes)
                    .and_then(|_| file.sync_all())
                    .map_err(Failure::io)?;
                Ok(Some(json!({"output":output,"bytes":bytes.len()})))
            } else {
                Ok(Some(result))
            }
        }
        "tracking" => {
            use skillstore_port::tracking;
            let opts = Options::parse(args, &["directory", "skills-root", "output"], &[])?;
            opts.arity(1, 2)?;
            let path = std::path::Path::new(opts.require("directory")?);
            let p = &opts.positionals;
            let value = match p[0].as_str() {
                "backup" if p.len() == 1 => tracking::create_snapshot(
                    path,
                    std::path::Path::new(opts.require("skills-root")?),
                ),
                "list" if p.len() == 1 => tracking::list_snapshots(path),
                "restore" if p.len() == 2 => tracking::restore_snapshot(
                    path,
                    &p[1],
                    std::path::Path::new(opts.require("output")?),
                ),
                _ => return Err(Failure::usage("expected tracking backup, list, or restore")),
            }
            .map_err(|e| {
                let (code, status) = match e.code {
                    "usage_error" => ("usage_error", 64),
                    "not_found" => ("not_found", 7),
                    "conflict" => ("conflict", 3),
                    "integrity_error" => ("integrity_error", 4),
                    _ => ("io_or_data_error", 1),
                };
                Failure::new(code, status, e.message)
            })?;
            Ok(Some(value))
        }
        "backup-hermes" | "restore-hermes" => {
            let value = if cmd == "backup-hermes" {
                let opts = Options::parse(args, &["profile-root", "output", "if-changed-to"], &[])?;
                opts.arity(0, 0)?;
                let profile = opts.require("profile-root")?;
                match (opts.get("output"), opts.get("if-changed-to")) {
                    (Some(output), None) => {
                        skillstore_port::hermes_fs::backup_hermes(profile, output)
                    }
                    (None, Some(directory)) => {
                        skillstore_port::hermes_fs::backup_hermes_if_changed(profile, directory)
                    }
                    _ => {
                        return Err(Failure::syntax(
                            "pass exactly one of --output or --if-changed-to",
                        ))
                    }
                }
            } else {
                let opts = Options::parse(args, &["sha256", "output"], &[])?;
                opts.arity(1, 1)?;
                skillstore_port::hermes_fs::restore_hermes(
                    &opts.positionals[0],
                    opts.require("sha256")?,
                    opts.require("output")?,
                )
            }
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    Failure::new("conflict", 3, e.to_string())
                } else {
                    Failure::io(e)
                }
            })?;
            Ok(Some(value))
        }
        "mcp" => {
            let options = Options::parse(
                args,
                &[
                    "target",
                    "harness",
                    "scope",
                    "root",
                    "source-root",
                    "backup-dir",
                ],
                &[],
            )?;
            options.arity(0, 0)?;
            let target = match (options.get("target"), options.get("harness")) {
                (Some(path), None)
                    if options.get("scope").is_none() && options.get("root").is_none() =>
                {
                    path.into()
                }
                (None, Some(harness)) => {
                    let plan = skillstore_port::targets::plan_target(
                        harness,
                        options.require("scope")?,
                        options.require("root")?,
                    )
                    .map_err(|e| Failure::usage(e.to_string()))?;
                    if !plan.managed_install {
                        return Err(Failure::usage("this named target is advisory only"));
                    }
                    plan.target
                }
                _ => return Err(Failure::usage("pass exactly one of --target or --harness")),
            };
            let remote = global.remote()?;
            let root = global.store().ok().map(std::path::Path::new);
            let target_path = std::path::Path::new(&target);
            let absolute_target =
                skillstore_port::install_layout::InstallationLayout::open(target_path)
                    .map_err(Failure::io)?
                    .target_path()
                    .to_owned();
            let backup = match options.get("backup-dir") {
                Some(directory)
                    if options.get("harness") == Some("hermes")
                        && options.get("scope") == Some("profile") =>
                {
                    let home = options.require("root")?;
                    let dir = std::path::Path::new(directory);
                    if !dir.is_absolute()
                        || !dir.is_dir()
                        || dir.starts_with(home)
                        || std::path::Path::new(home).starts_with(dir)
                    {
                        return Err(Failure::usage("backup directory must be an existing absolute directory outside the active Hermes profile"));
                    }
                    Some((home, directory))
                }
                Some(_) => {
                    return Err(Failure::usage(
                        "--backup-dir requires --harness hermes --scope profile --root PATH",
                    ))
                }
                None => None,
            };
            let source = if let Some(source) = options.get("source-root") {
                if remote.is_some()
                    && env::var("SKILLSTORE_TOKEN")
                        .ok()
                        .is_none_or(|token| token.is_empty())
                {
                    return Err(Failure::usage(
                        "MCP contributions to a remote registry require SKILLSTORE_TOKEN",
                    ));
                }
                let path = std::path::Path::new(source);
                if path.starts_with(&absolute_target) || absolute_target.starts_with(path) {
                    return Err(Failure::usage(
                        "contribution and installation directories must not overlap",
                    ));
                }
                let target_peer = absolute_target
                    .to_str()
                    .filter(|p| std::path::Path::new(p).is_dir());
                let root_peer = root.and_then(|p| p.to_str()).filter(|p| {
                    std::path::Path::new(p).is_absolute() && std::path::Path::new(p).is_dir()
                });
                let backup_peer = backup.map(|(_, directory)| directory);
                let peers = [target_peer, root_peer, backup_peer]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>();
                Some(
                    skillstore_port::contribution::ContributionSource::new(source, &peers)
                        .map_err(Failure::io)?,
                )
            } else {
                None
            };
            let setup = mcp_local::Setup {
                root: root.map(std::path::Path::to_owned),
                remote,
                target: target_path.to_owned(),
                source,
                backup: backup.map(|(home, directory)| (home.to_owned(), directory.to_owned())),
                actor: global
                    .specified_actor
                    .as_deref()
                    .unwrap_or("mcp-contributor")
                    .to_owned(),
            };
            mcp_local::serve(setup).map_err(Failure::io)?;
            Ok(None)
        }
        "service" => {
            use skillstore_port::service::{self, Scope};
            let options = Options::parse(args, &["run-as"], &["user", "system", "dry-run"])?;
            options.arity(1, 1)?;
            if options.positionals[0] != "install"
                || (options.get("user").is_some() && options.get("system").is_some())
            {
                return Err(Failure::usage(
                    "expected service install with a single scope",
                ));
            }
            let scope = if options.get("system").is_some() {
                Scope::System
            } else {
                Scope::User
            };
            let executable = service::invoked_executable(&env::args().next().unwrap_or_default())
                .map_err(|err| Failure::usage(err.to_string()))?;
            let store = global.store()?;
            let config_home = env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from);
            let dry_run = options.get("dry-run").is_some();
            let plan = service::install(
                Some(std::path::Path::new(store)),
                scope,
                options.get("run-as"),
                &executable,
                config_home.as_deref(),
                dry_run,
            )
            .map_err(|err| Failure::usage(err.to_string()))?;
            Ok(Some(json!({"path":plan.path,"unit":plan.unit,
                "scope": if scope == Scope::System { "system" } else { "user" },
                "dry_run":dry_run,"manager_activated":false})))
        }
        "token" => {
            let options = Options::parse(args, &["token-file"], &["tracked-operator"])?;
            options.arity(1, 1)?;
            global.registry()?;
            let name = &options.positionals[0];
            let tracked = options.get("tracked-operator").is_some();
            if tracked
                && (global.kind != "human"
                    || name.is_empty()
                    || name.len() > 128
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._:@-".contains(&b)))
            {
                return Err(Failure::usage(
                    "the tracked-skills operator grant requires a valid human actor ID",
                ));
            }
            let t = time::OffsetDateTime::now_utc();
            let created = format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                t.year(),
                u8::from(t.month()),
                t.day(),
                t.hour(),
                t.minute(),
                t.second()
            );
            let output = options.require("token-file")?;
            access_tokens::mint_to_file(
                std::path::Path::new(global.store()?),
                name,
                &global.kind,
                tracked,
                &created,
                std::path::Path::new(output),
            )
            .map_err(Failure::io)?;
            Ok(Some(json!({"token_file": output, "actor": name})))
        }
        "revoke" => {
            let options = Options::parse(args, &[], &[])?;
            options.arity(1, 1)?;
            global.registry()?;
            let count = access_tokens::revoke(
                std::path::Path::new(global.store()?),
                &options.positionals[0],
            )
            .map_err(Failure::io)?;
            Ok(Some(json!({"revoked": count})))
        }
        _ => command(global, cmd, args).map(Some),
    }
}

fn main() -> ExitCode {
    let args = env::args().skip(1).collect::<Vec<_>>();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if args
        .get(..2)
        .is_some_and(|pair| pair == ["tracked", "bootstrap-hermes"])
        || (args.first().is_some_and(|arg| arg.starts_with("--"))
            && parse_global(&args).is_ok_and(|(_, command, rest)| {
                command == "tracked" && rest.first().is_some_and(|arg| arg == "bootstrap-hermes")
            }))
    {
        use skillstore_port::bootstrap_hermes::{self, Failure};
        let result = if args.as_slice() == ["tracked", "bootstrap-hermes"] {
            bootstrap_hermes::run()
        } else {
            Err(Failure::InvalidRequest)
        };
        return match result {
            Ok(receipt) => {
                println!("{receipt}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                println!("{}", json!({"schema": 1, "status": error.code()}));
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if args.first().is_some_and(|arg| arg == "auto-sync")
        && args.as_slice() != ["auto-sync", "--help"]
    {
        let result = if args.len() == 1 {
            skillstore_port::auto_sync::run(std::io::stdin().lock())
        } else {
            Err("invalid-config")
        };
        return match result {
            Ok(receipt) => {
                println!("{receipt}");
                ExitCode::SUCCESS
            }
            Err(status) => {
                eprintln!("{status}");
                ExitCode::FAILURE
            }
        };
    }
    if args
        .iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| a == "--help" || a == "-h")
    {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if args.as_slice() == ["--version"] {
        println!("skillstore-rust {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let result = parse_global(&args).and_then(|(global, cmd, args)| {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            native_special(&global, cmd, args)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            command(&global, cmd, args).map(Some)
        }
    });
    match result {
        Ok(Some(result)) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&result).expect("an owned JSON value serializes")
            );
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::SUCCESS,
        Err(error) => {
            if error.code == "cli_syntax" {
                eprintln!("soulsteads-skillstore: error: {}", error.message);
            } else {
                eprintln!("{}", error.payload());
            }
            ExitCode::from(error.status)
        }
    }
}
