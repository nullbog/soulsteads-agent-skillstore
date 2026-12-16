//! Skillstore MCP JSONL transport backed by the official MCP SDK. The caller supplies only active tool definitions
//! and a dispatcher returning client-safe result/error payloads.
use rmcp::{
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig,
        Tool,
    },
    service::{RequestContext, RoleServer},
    transport::{async_rw::AsyncRwTransport, stdio_pipes},
    ErrorData, ServerHandler, ServiceExt,
};
use serde_json::{json, Map, Value};
use std::fmt::Write as _;
use std::{
    io,
    sync::{Arc, Mutex},
};

pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// The shared Python-side catalog, in wire order. Before advertising these definitions,
/// retain only tools backed by the dispatcher's available operations and configuration.
pub fn definitions(contribution: bool, backup: bool) -> Vec<Value> {
    fn tool(
        name: &str,
        description: &str,
        properties: &[(&str, &str)],
        required: &[&str],
    ) -> Value {
        let properties = properties
            .iter()
            .map(|(key, description)| {
                (
                    key.to_string(),
                    json!({"type":"string","description":description}),
                )
            })
            .collect::<Map<String, Value>>();
        json!({
            "name":format!("skillstore_{name}"), "description":description,
            "annotations":{
                "readOnlyHint":matches!(name, "search" | "inspect"),
                "destructiveHint":matches!(name, "install" | "rollback" | "uninstall"),
                "idempotentHint":!matches!(name, "propose" | "submit" | "backup_hermes"),
                "openWorldHint":matches!(name, "search" | "inspect" | "preview" | "install" | "propose" | "submit")
            },
            "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}
        })
    }
    let mut tools = vec![
        tool("search", "Discover reviewed portable skills.", &[("query", "Search terms")], &[]),
        tool("inspect", "Inspect source, immutable digest, review and versions.",
            &[("name", "Skill name"), ("version", "Exact version; omitted lists versions")], &["name"]),
        tool("preview", "Inspect update diff before selective adoption; refuses local modifications.",
            &[("name", "Skill name"), ("version", "Exact reviewed version")], &["name"]),
        tool("install", "Install a reviewed skill into the configured target. Refuses active registered sessions or local changes.",
            &[("name", "Skill name"), ("version", "Exact version")], &["name", "version"]),
        tool("rollback", "Restore a prior locally cached reviewed version; preserves history and refuses local changes.",
            &[("name", "Skill name"), ("version", "Prior installed version")], &["name", "version"]),
        tool("uninstall", "Remove a clean Skillstore-owned skill from discovery while preserving offline recovery history.",
            &[("name", "Skill name")], &["name"]),
        tool("status", "Inspect installed provenance and active session registrations.", &[], &[]),
    ];
    if contribution {
        tools.push(tool("submit", "Send one staged package to the configured registry as a pending version. Does not approve or install it.",
            &[
                ("name", "Exact skill name"), ("path", "Relative package directory under the configured source root"),
                ("version", "New version"), ("source_uri", "HTTPS source URL without credentials, query or fragment"),
                ("revision", "Immutable source revision"), ("changelog", "Optional summary of changes"),
            ], &["name", "path", "version", "source_uri", "revision"]));
        tools.push(tool("propose", "Send one staged package to the configured registry as an improvement proposal. Does not approve or install it.",
            &[
                ("name", "Exact skill name"), ("path", "Relative package directory under the configured source root"),
                ("base_version", "Exact released base version"), ("rationale", "Why the changes are needed"),
            ], &["name", "path", "base_version", "rationale"]));
    }
    if backup {
        tools.push(tool("backup_hermes", "Create a private local archive of the configured Hermes profile's skills. Does not read the rest of the profile or upload anything.", &[], &[]));
    }
    tools
}

/// Serve on real standard streams, with the SDK handling bounded JSONL framing,
/// lifecycle, protocol negotiation and JSON-RPC envelopes.
pub fn serve<F>(version: &str, tools: &[Value], dispatch: F) -> io::Result<()>
where
    F: FnMut(&str, &Map<String, Value>) -> Result<Value, Value> + Send + 'static,
{
    let typed_tools = tools
        .iter()
        .cloned()
        .map(serde_json::from_value)
        .collect::<Result<Vec<Tool>, _>>()
        .map_err(io::Error::other)?;
    // Keep an owning reference outside the runtime. A dispatch closure may own
    // a blocking HTTP client whose final drop must also happen outside Tokio.
    let dispatch = Arc::new(Mutex::new(dispatch));
    let handler = Handler {
        version: version.to_owned(),
        tools: Arc::from(tools),
        typed_tools,
        dispatch: Arc::clone(&dispatch),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let (read, write) = stdio_pipes();
        let transport = AsyncRwTransport::new(read, write).with_max_line_length(MAX_FRAME_BYTES);
        let service = handler
            .serve(transport)
            .await
            .map_err(|_| io::Error::other("MCP initialization failed"))?;
        service
            .waiting()
            .await
            .map_err(|_| io::Error::other("MCP service task failed"))?;
        Ok(())
    })
}

struct Handler<F> {
    version: String,
    tools: Arc<[Value]>,
    typed_tools: Vec<Tool>,
    dispatch: Arc<Mutex<F>>,
}

impl<F> ServerHandler for Handler<F>
where
    F: FnMut(&str, &Map<String, Value>) -> Result<Value, Value> + Send + 'static,
{
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("skillstore", &self.version))
            .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.typed_tools.clone()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let tools = Arc::clone(&self.tools);
        let dispatch = Arc::clone(&self.dispatch);
        tokio::task::spawn_blocking(move || {
            let args = request.arguments.unwrap_or_default();
            let result = match validated(&tools, Some(request.name.as_ref()), Some(&args)) {
                Ok((name, args)) => {
                    let mut dispatch = dispatch.lock().map_err(|_| {
                        ErrorData::internal_error("MCP tool dispatch unavailable", None)
                    })?;
                    match dispatch(name, args) {
                        Ok(data) => tool_result(&data, false),
                        Err(data) => tool_result(&data, true),
                    }
                }
                Err(message) => tool_result(
                    &json!({"ok":false,"error":"usage_error","message":message}),
                    true,
                ),
            };
            Ok(result.into())
        })
        .await
        .map_err(|_| ErrorData::internal_error("MCP tool dispatch failed", None))?
    }
}

fn validated<'a, 'b>(
    tools: &[Value],
    name: Option<&'a str>,
    args: Option<&'b Map<String, Value>>,
) -> Result<(&'a str, &'b Map<String, Value>), &'static str> {
    let name = name.ok_or("unknown tool")?;
    let tool = tools
        .iter()
        .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
        .ok_or("unknown tool")?;
    let args = args.ok_or("invalid tool arguments")?;
    let schema = &tool["inputSchema"];
    let properties = schema["properties"]
        .as_object()
        .ok_or("invalid tool arguments")?;
    let required = schema["required"]
        .as_array()
        .ok_or("invalid tool arguments")?;
    if args
        .iter()
        .any(|(name, value)| !properties.contains_key(name) || !value.is_string())
        || required
            .iter()
            .any(|name| name.as_str().is_none_or(|name| !args.contains_key(name)))
    {
        return Err("invalid tool arguments");
    }
    Ok((name, args))
}

fn tool_result(data: &Value, is_error: bool) -> CallToolResult {
    let mut text = String::new();
    write_text_json(data, &mut text);
    let content = vec![ContentBlock::text(text)];
    if is_error {
        CallToolResult::error(content)
    } else {
        CallToolResult::success(content)
    }
}

// The Python wire encodes the text payload using json.dumps (ASCII escapes and
// readable separators). Map order isn't semantically meaningful across runtimes.
fn write_text_json(data: &Value, out: &mut String) {
    match data {
        Value::Object(entries) => {
            out.push('{');
            for (i, (key, value)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_escaped_text(key, out);
                out.push_str(": ");
                write_text_json(value, out);
            }
            out.push('}');
        }
        Value::Array(values) => {
            out.push('[');
            for (i, value) in values.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_text_json(value, out);
            }
            out.push(']');
        }
        Value::String(value) => write_escaped_text(value, out),
        value => out.push_str(&value.to_string()),
    }
}

fn write_escaped_text(value: &str, out: &mut String) {
    for ch in serde_json::to_string(value)
        .expect("strings are JSON encodable")
        .chars()
    {
        if ch.is_ascii() && ch != '\u{7f}' {
            out.push(ch);
        } else {
            let mut units = [0; 2];
            for unit in ch.encode_utf16(&mut units) {
                write!(out, "\\u{unit:04x}").expect("writing a string is infallible");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn complete_catalog_matches_python_oracle() {
        use sha2::{Digest, Sha256};
        // Python: sha256(json.dumps(available_tools(source, backup), sort_keys=True,
        // separators=(",", ":")).encode()), with both optional capabilities enabled.
        let catalog = serde_json::to_vec(&definitions(true, true)).unwrap();
        assert_eq!(
            format!("{:x}", Sha256::digest(catalog)),
            "4cf22f7ddf94da0b6f9a63e3f9a20dde2636e1bdf16cc145876bc4d56bb564ed"
        );
        assert_eq!(definitions(false, false).len(), 7);
        assert_eq!(definitions(true, false).len(), 9);
        assert_eq!(definitions(false, true).len(), 8);
    }

    #[test]
    fn typed_catalog_and_tool_payload_match_python() {
        let tools = definitions(true, true);
        for original in &tools {
            let typed: Tool = serde_json::from_value(original.clone()).unwrap();
            assert_eq!(serde_json::to_value(typed).unwrap(), *original);
        }
        let args = json!({"name":"a"});
        assert!(validated(&tools, Some("skillstore_inspect"), args.as_object()).is_ok());
        assert_eq!(
            validated(&tools, Some("not_advertised"), args.as_object()),
            Err("unknown tool")
        );
        let args = json!({"name":20});
        assert_eq!(
            validated(&tools, Some("skillstore_inspect"), args.as_object()),
            Err("invalid tool arguments")
        );
        let result =
            serde_json::to_value(tool_result(&json!({"name":"a","versions":["一🦉"]}), false))
                .unwrap();
        assert_eq!(result["isError"], false);
        assert_eq!(
            result["content"][0]["text"],
            r#"{"name": "a", "versions": ["\u4e00\ud83e\udd89"]}"#
        );
    }
}
