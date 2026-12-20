//! Native JSONL MCP adapter with explicit local/remote catalog and target.

use crate::{
    contribution::{self, ContributionSource},
    managed_install as install, mcp_stdio,
    registry::Registry,
    remote_client::{encode_package, RemoteClient},
};
use serde_json::{json, Map, Value};
use std::path::PathBuf;

fn rejected(code: &str, value: impl ToString) -> Value {
    json!({"ok": false, "error": code, "message": value.to_string()})
}
fn target_error(e: install::ManagedError) -> Value {
    use install::ManagedError as M;
    match e {
        M::Remote(inner) => inner.to_payload(),
        other => {
            let code = match &other {
                M::Message(text)
                    if text.starts_with("installation requires")
                        || text.starts_with("release changed") =>
                {
                    "not_reviewed"
                }
                M::Message(text)
                    if text == "skill is not installed"
                        || text == "version is not in local recovery history" =>
                {
                    "not_found"
                }
                M::Layout(_) | M::Message(_) => "conflict",
                M::Package(_) => "integrity_error",
                _ => "io_or_data_error",
            };
            rejected(code, other)
        }
    }
}

pub struct Setup {
    pub root: Option<PathBuf>,
    pub remote: Option<RemoteClient>,
    pub target: PathBuf,
    pub source: Option<ContributionSource>,
    pub backup: Option<(String, String)>,
    pub actor: String,
}

pub fn serve(setup: Setup) -> std::io::Result<()> {
    let definitions = mcp_stdio::definitions(setup.source.is_some(), setup.backup.is_some());
    mcp_stdio::serve(
        env!("CARGO_PKG_VERSION"),
        &definitions,
        move |tool: &str, args: &Map<String, Value>| {
            let target = setup.target.as_path();
            let val = |name: &str| args.get(name).and_then(Value::as_str);
            let required = |name: &str| {
                val(name).ok_or_else(|| rejected("usage_error", format!("missing {name}")))
            };
            match tool {
                "skillstore_status" => return install::status(target, true).map_err(target_error),
                "skillstore_uninstall" => {
                    return install::uninstall(target, required("name")?).map_err(target_error)
                }
                "skillstore_rollback" => {
                    return install::rollback(target, required("name")?, required("version")?)
                        .map_err(target_error)
                }
                "skillstore_backup_hermes" => {
                    let (home, directory) = setup
                        .backup
                        .as_ref()
                        .ok_or_else(|| rejected("usage_error", "backup is not configured"))?;
                    let output = format!(
                        "{directory}/hermes-skills-{}.tar.gz",
                        crate::submission::random_event_id()
                            .map_err(|e| rejected("io_or_data_error", e))?
                    );
                    return crate::hermes_fs::backup_hermes(home, &output)
                        .map_err(|e| rejected("io_or_data_error", e));
                }
                _ => {}
            }
            if matches!(tool, "skillstore_submit" | "skillstore_propose") {
                if setup.root.is_none() && setup.remote.is_none() {
                    return Err(rejected(
                        "store_unavailable",
                        "no local or remote store configured",
                    ));
                }
                let source = setup.source.as_ref().ok_or_else(|| {
                    rejected("usage_error", "contribution source is not configured")
                })?;
                let name = required("name")?;
                let files = source
                    .read_package(required("path")?)
                    .map_err(|e| rejected("usage_error", e))?
                    .into_iter()
                    .map(|(name, (content, executable))| {
                        (
                            name,
                            crate::package::File {
                                content,
                                executable,
                            },
                        )
                    })
                    .collect::<crate::package::Tree>();
                let report = crate::validation::validate(
                    files.iter().map(|(name, file)| (name.as_str(), file)),
                    Some(name),
                );
                if !report.ok {
                    return Err(
                        json!({"ok":false,"error":"validation_failed","message":"package failed validation","report":report}),
                    );
                }
                let archive =
                    crate::package::pack(&files).map_err(|e| rejected("validation_failed", e))?;
                if tool == "skillstore_submit" {
                    let uri = required("source_uri")?;
                    let revision = required("revision")?;
                    contribution::validate_provenance(uri, revision)
                        .map_err(|e| rejected("usage_error", e))?;
                    let version = required("version")?;
                    let changelog = val("changelog").unwrap_or("");
                    let provenance = json!({"type":"source","uri":uri,"revision":revision});
                    return if let Some(remote) = setup.remote.as_ref() {
                        remote.call("submit",json!({"package_b64":encode_package(&archive),"version":version,"source":provenance,"changelog":changelog}))
                            .map_err(|e| e.to_payload())
                    } else {
                        crate::submission::submit_local(
                            setup.root.as_deref().expect("checked local store"),
                            &archive,
                            version,
                            &setup.actor,
                            "agent",
                            provenance,
                            changelog,
                        )
                        .map_err(|e| rejected("conflict", e))
                    };
                }
                let base = required("base_version")?;
                let rationale = required("rationale")?;
                return if let Some(remote) = setup.remote.as_ref() {
                    remote.call("propose",json!({"package_b64":encode_package(&archive),"skill":name,"base_version":base,"rationale":rationale}))
                        .map_err(|e| e.to_payload())
                } else {
                    let actor = json!({"actor":setup.actor,"kind":"agent","authenticated":false});
                    crate::proposal_store::propose(
                        setup.root.as_deref().expect("checked local store"),
                        name,
                        base,
                        &actor,
                        rationale,
                        &archive,
                        None,
                    )
                    .map_err(|e| rejected("conflict", e))
                };
            }
            if let Some(remote) = setup.remote.as_ref() {
                return match tool {
                    "skillstore_search" => remote
                        .call("list_skills", json!({"query":val("query")}))
                        .map_err(|e| e.to_payload()),
                    "skillstore_inspect" => {
                        if let Some(version) = val("version") {
                            remote
                                .call(
                                    "release",
                                    json!({"name":required("name")?,"version":version}),
                                )
                                .map_err(|e| e.to_payload())
                        } else {
                            remote
                                .call("skill_info", json!({"name":required("name")?}))
                                .map_err(|e| e.to_payload())
                        }
                    }
                    "skillstore_preview" => install::preview_remote(
                        target,
                        remote,
                        required("name")?,
                        val("version"),
                        true,
                    )
                    .map_err(target_error),
                    "skillstore_install" => install::install_remote(
                        target,
                        remote,
                        required("name")?,
                        Some(required("version")?),
                    )
                    .map_err(target_error),
                    _ => Err(rejected("usage_error", "unknown native MCP tool")),
                };
            }
            let root = setup
                .root
                .as_deref()
                .ok_or_else(|| rejected("store_unavailable", "no local store configured"))?;
            let registry = Registry::open(root).map_err(|e| rejected("store_unavailable", e))?;
            let read_error = |e| crate::rpc_dispatch::RpcError::from(e).body;
            match tool {
                "skillstore_search" => Ok(json!(registry
                    .list_skills(val("query"), false)
                    .map_err(read_error)?)),
                "skillstore_inspect" => {
                    let name = required("name")?;
                    if let Some(version) = val("version") {
                        registry.release(name, version).map_err(read_error)
                    } else {
                        registry.skill_info(name).map_err(read_error)
                    }
                }
                "skillstore_preview" => {
                    install::preview(target, root, required("name")?, val("version"), true)
                        .map_err(target_error)
                }
                "skillstore_install" => {
                    install::install(target, root, required("name")?, Some(required("version")?))
                        .map_err(target_error)
                }
                _ => Err(rejected("usage_error", "unknown native MCP tool")),
            }
        },
    )
}
