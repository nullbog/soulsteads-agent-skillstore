//! Native JSONL MCP adapter for explicitly configured local targets.
//! Contributions and backups are not advertised until their Rust paths exist.

use crate::{managed_install as install, mcp_stdio, registry::Registry};
use serde_json::{json, Map, Value};
use std::{
    io::{BufRead, Write},
    path::Path,
};

fn rejected(code: &str, value: impl ToString) -> Value {
    json!({"ok": false, "error": code, "message": value.to_string()})
}

pub fn serve<R: BufRead, W: Write>(
    reader: R,
    writer: W,
    root: Option<&Path>,
    target: &Path,
) -> std::io::Result<()> {
    let definitions = mcp_stdio::definitions(false, false);
    mcp_stdio::serve(
        reader,
        writer,
        env!("CARGO_PKG_VERSION"),
        &definitions,
        |tool: &str, args: &Map<String, Value>| {
            let val = |name: &str| args.get(name).and_then(Value::as_str);
            let required = |name: &str| {
                val(name).ok_or_else(|| rejected("usage_error", format!("missing {name}")))
            };
            let target_error = |e: install::ManagedError| {
                use install::ManagedError as M;
                let code = match &e {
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
                rejected(code, e)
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
                _ => {}
            }
            let root =
                root.ok_or_else(|| rejected("store_unavailable", "no local store configured"))?;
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
