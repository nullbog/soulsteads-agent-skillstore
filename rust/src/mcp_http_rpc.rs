//! Read-only Skillstore projection exposed through the official MCP SDK.

use rmcp::{
    model::*,
    service::{RequestContext, RoleServer},
    ErrorData as McpError, ServerHandler,
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Map, Value};
use std::{fmt::Write as _, sync::Arc};
use tokio::sync::Semaphore;

pub const MAX_BODY: usize = 64 * 1024;
pub type Dispatcher = dyn Fn(&str, &Map<String, Value>) -> Result<Value, CallError> + Send + Sync;
type Callback<'a> = &'a dyn Fn(&str, &Map<String, Value>) -> Result<Value, CallError>;

#[derive(Debug)]
pub enum CallError {
    /// Python-style already serialized error envelope for tool results.
    Usage(Value),
    NotFound,
    NotReviewed,
    Unavailable,
}

fn tools() -> Value {
    let annotations = json!({"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":true});
    json!([
      {"name":"skillstore_search","description":"Discover reviewed portable skills.",
       "annotations":annotations,"inputSchema":{"type":"object","properties":{"query":{"type":"string","description":"Search terms"}},
       "required":[],"additionalProperties":false}},
      {"name":"skillstore_inspect","description":"Inspect the latest or an exact reviewed release, including its digest and provenance.",
       "annotations":annotations,"inputSchema":{"type":"object","properties":{"name":{"type":"string","description":"Skill name"},
       "version":{"type":"string","description":"Exact version; omitted lists versions"}},"required":["name"],"additionalProperties":false}}
    ])
}

fn py_string(value: &str, output: &mut String) {
    for c in serde_json::to_string(value)
        .expect("string is JSON serializable")
        .chars()
    {
        if c >= '\u{7f}' {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                write!(output, "\\u{unit:04x}").expect("String writes cannot fail");
            }
        } else {
            output.push(c);
        }
    }
}

// Match Python's spaces and ASCII escaping for embedded JSON text. Object
// field insertion order is not preserved with the default serde_json map.
fn py_text(value: &Value, output: &mut String) {
    match value {
        Value::String(v) => py_string(v, output),
        Value::Array(items) => {
            output.push('[');
            for (i, item) in items.iter().enumerate() {
                if i != 0 {
                    output.push_str(", ");
                }
                py_text(item, output);
            }
            output.push(']');
        }
        Value::Object(items) => {
            output.push('{');
            for (i, (key, item)) in items.iter().enumerate() {
                if i != 0 {
                    output.push_str(", ");
                }
                py_string(key, output);
                output.push_str(": ");
                py_text(item, output);
            }
            output.push('}');
        }
        other => output.push_str(&other.to_string()),
    }
}

fn tool_result(data: Value, is_error: bool) -> Value {
    let mut text = String::new();
    py_text(&data, &mut text);
    json!({"content":[{"type":"text","text":text}],"isError":is_error})
}

fn tool_usage(message: &str) -> CallError {
    CallError::Usage(json!({"ok":false,"error":"usage_error","message":message}))
}

fn valid_skill_name(name: &str) -> bool {
    name.len() <= 64
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

fn call_catalog(params: &Map<String, Value>, callback: Callback<'_>) -> Result<Value, CallError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| tool_usage("unknown tool"))?;
    let allowed: &[&str] = match name {
        "skillstore_search" => &["query"],
        "skillstore_inspect" => &["name", "version"],
        _ => return Err(tool_usage("unknown tool")),
    };
    let empty = Map::new();
    let args = match params.get("arguments") {
        None => &empty,
        Some(Value::Object(args)) => args,
        Some(_) => return Err(tool_usage("invalid tool arguments")),
    };
    if args
        .iter()
        .any(|(key, value)| !allowed.contains(&key.as_str()) || !value.is_string())
        || (name == "skillstore_inspect" && !args.contains_key("name"))
    {
        return Err(tool_usage("invalid tool arguments"));
    }
    if name == "skillstore_inspect" {
        if !args
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(valid_skill_name)
        {
            return Err(tool_usage("invalid skill name"));
        }
        return match callback(name, args) {
            Ok(release) if release.get("status").and_then(Value::as_str) == Some("reviewed") => {
                Ok(release)
            }
            Ok(_) | Err(CallError::NotFound | CallError::NotReviewed) => Err(CallError::NotFound),
            Err(other) => Err(other),
        };
    }
    let mut rows = callback(name, args)?;
    let rows = rows.as_array_mut().ok_or(CallError::Unavailable)?;
    for row in rows.iter_mut() {
        let versions = row
            .get_mut("versions")
            .and_then(Value::as_array_mut)
            .ok_or(CallError::Unavailable)?;
        versions
            .retain(|version| version.get("status").and_then(Value::as_str) == Some("reviewed"));
    }
    Ok(Value::Array(std::mem::take(rows)))
}

#[derive(Clone)]
pub(crate) struct SkillstoreMcp {
    pub version: Arc<str>,
    pub catalog: Arc<Dispatcher>,
    pub skills: Option<Arc<Dispatcher>>,
    pub jobs: Arc<Semaphore>,
}

fn internal() -> McpError {
    McpError::internal_error("Skillstore content unavailable", None)
}

fn typed<T: DeserializeOwned>(value: Value) -> Result<T, McpError> {
    serde_json::from_value(value).map_err(|_| internal())
}

fn params(input: impl Serialize) -> Result<Map<String, Value>, McpError> {
    match serde_json::to_value(input).map_err(|_| internal())? {
        Value::Null => Ok(Map::new()),
        Value::Object(mut value) => {
            value.remove("_meta");
            Ok(value)
        }
        _ => Err(internal()),
    }
}

impl SkillstoreMcp {
    async fn skill<T: DeserializeOwned>(
        &self,
        method: &'static str,
        input: impl Serialize,
        context: RequestContext<RoleServer>,
    ) -> Result<T, McpError> {
        let Some(callback) = self.skills.clone().filter(|_| {
            context
                .protocol_version()
                .is_some_and(|version| version == ProtocolVersion::V_2026_07_28)
        }) else {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "method not found",
                None,
            ));
        };
        let arguments = params(input)?;
        let slot = self
            .jobs
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| internal())?;
        let result = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            callback(method, &arguments)
        })
        .await
        .map_err(|_| internal())?;
        match result {
            Ok(mut data) => {
                data["resultType"] = "complete".into();
                data["ttlMs"] = 0.into();
                data["cacheScope"] = "private".into();
                typed(data)
            }
            Err(CallError::NotFound | CallError::NotReviewed | CallError::Usage(_)) => Err(
                McpError::invalid_params("skill, resource or cursor not available", None),
            ),
            Err(_) => Err(internal()),
        }
    }
}

impl ServerHandler for SkillstoreMcp {
    fn supported_protocol_versions(&self) -> std::borrow::Cow<'static, [ProtocolVersion]> {
        const SUPPORTED: &[ProtocolVersion] = &[
            ProtocolVersion::V_2025_03_26,
            ProtocolVersion::V_2025_06_18,
            ProtocolVersion::V_2025_11_25,
            ProtocolVersion::V_2026_07_28,
        ];
        std::borrow::Cow::Borrowed(SUPPORTED)
    }

    fn get_info(&self) -> ServerConfig {
        let mut capabilities = json!({"tools":{}});
        if self.skills.is_some() {
            capabilities["resources"] = json!({});
            capabilities["extensions"] = json!({"io.modelcontextprotocol/skills":{}});
        }
        ServerConfig::new(
            serde_json::from_value(capabilities).expect("fixed Skillstore MCP capabilities"),
        )
        .with_server_info(Implementation::new("skillstore", self.version.as_ref()))
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        context.peer.set_peer_info(request.clone());
        let mut result = self.negotiate_initialize(&request)?;
        result.capabilities.resources = None;
        result.capabilities.extensions = None;
        Ok(result)
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        typed(
            json!({"tools":tools(),"resultType":"complete","ttlMs":300000,"cacheScope":"private"}),
        )
    }

    async fn call_tool(
        &self,
        input: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let arguments = params(input)?;
        let catalog = self.catalog.clone();
        let slot = self
            .jobs
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| internal())?;
        let result = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            call_catalog(&arguments, &*catalog)
        })
        .await
        .map_err(|_| internal())?;
        let mut value = match result {
            Ok(data) => tool_result(data, false),
            Err(CallError::Usage(data)) => tool_result(data, true),
            Err(CallError::NotFound) => tool_result(
                json!({"ok":false,"error":"not_found","message":"reviewed release not found"}),
                true,
            ),
            Err(_) => return Err(internal()),
        };
        value["resultType"] = "complete".into();
        typed::<CallToolResult>(value).map(Into::into)
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        self.skill("resources/list", request, context).await
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        self.skill("resources/templates/list", request, context)
            .await
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        self.skill::<ReadResourceResult>("resources/read", request, context)
            .await
            .map(Into::into)
    }

    async fn list_skills(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListSkillsResult, McpError> {
        self.skill("skills/list", request, context).await
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetSkillResult, McpError> {
        self.skill("skills/get", request, context).await
    }
}
