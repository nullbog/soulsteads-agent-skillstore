//! Pure, stateless processing for Skillstore's read-only MCP Streamable HTTP.
//! The embedding transport owns network binding, framing, and authentication.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Map, Value};
use std::fmt::Write as _;

pub const MODERN: &str = "2026-07-28";
pub const LEGACY: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
pub const VERSIONS: [&str; 4] = [MODERN, LEGACY[0], LEGACY[1], LEGACY[2]];
pub const MAX_BODY: usize = 64 * 1024;
const EXTENSION: &str = "io.modelcontextprotocol/skills";
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";

pub type Headers<'a> = &'a [(&'a str, &'a str)];
pub type Callback<'a> = &'a dyn Fn(&str, &Map<String, Value>) -> Result<Value, CallError>;

#[derive(Debug, PartialEq)]
pub struct HttpReply {
    pub status: u16,
    pub headers: Vec<(&'static str, &'static str)>,
    pub body: Option<Value>,
}

#[derive(Debug, PartialEq)]
pub enum Admission {
    ReadBody(usize),
    Reply(HttpReply),
}

#[derive(Debug)]
pub enum CallError {
    /// Python-style already serialized error envelope for tool results.
    Usage(Value),
    NotFound,
    NotReviewed,
    Unavailable,
}

fn values<'a>(headers: Headers<'a>, name: &str) -> Vec<&'a str> {
    headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| *value)
        .collect()
}

fn empty(status: u16, extra: Option<(&'static str, &'static str)>) -> HttpReply {
    let mut headers = vec![("Cache-Control", "no-store"), ("Content-Length", "0")];
    headers.extend(extra);
    HttpReply {
        status,
        headers,
        body: None,
    }
}

fn json_reply(status: u16, body: Value) -> HttpReply {
    HttpReply {
        status,
        headers: vec![
            ("Cache-Control", "no-store"),
            ("Content-Type", "application/json"),
        ],
        body: Some(body),
    }
}

/// Apply the Python handler's admission order before reading the body.
/// Authentication is a result provided by the caller, not inferred here.
pub fn admit(
    method: &str,
    path: &str,
    headers: Headers<'_>,
    bound_port: u16,
    authenticated: bool,
) -> Admission {
    let hosts = values(headers, "Host");
    let admitted_host = hosts.len() == 1
        && [
            format!("127.0.0.1:{bound_port}"),
            format!("localhost:{bound_port}"),
        ]
        .iter()
        .any(|host| host.eq_ignore_ascii_case(hosts[0]));
    if !values(headers, "Origin").is_empty() || !admitted_host {
        return Admission::Reply(empty(403, None));
    }
    if path != "/mcp" {
        return Admission::Reply(empty(404, None));
    }
    if values(headers, "Authorization").len() != 1 || !authenticated {
        return Admission::Reply(empty(401, Some(("WWW-Authenticate", "Bearer"))));
    }
    if method != "POST" {
        return Admission::Reply(empty(405, Some(("Allow", "POST"))));
    }
    let content_types = values(headers, "Content-Type");
    if content_types.len() != 1
        || !content_types[0]
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("application/json")
    {
        return Admission::Reply(empty(415, None));
    }
    let accept = values(headers, "Accept");
    if !accept.is_empty()
        && !accept
            .iter()
            .flat_map(|header| header.split(','))
            .any(|part| {
                let item = part.split(';').next().unwrap_or("").trim();
                ["application/json", "application/*", "*/*"]
                    .iter()
                    .any(|accepted| item.eq_ignore_ascii_case(accepted))
            })
    {
        return Admission::Reply(empty(406, None));
    }
    let lengths = values(headers, "Content-Length");
    if lengths.len() != 1
        || !values(headers, "Transfer-Encoding").is_empty()
        || lengths[0].is_empty()
        || !lengths[0].bytes().all(|c| c.is_ascii_digit())
    {
        return Admission::Reply(empty(400, None));
    }
    if lengths[0].len() > 10 {
        return Admission::Reply(empty(413, None));
    }
    // Use u64 even on 32-bit targets; Python allows ten ASCII digits before the size check.
    match lengths[0].parse::<u64>() {
        Ok(n) if n <= MAX_BODY as u64 => Admission::ReadBody(n as usize),
        _ => Admission::Reply(empty(413, None)),
    }
}

fn valid_id(value: &Value) -> bool {
    value.is_string() || value.is_i64() || value.is_u64()
}

fn request_id(request: &Value) -> Value {
    request
        .get("id")
        .filter(|id| valid_id(id))
        .cloned()
        .unwrap_or(Value::Null)
}

fn rpc_error(code: i64, message: &str, id: Value, data: Option<Value>) -> Value {
    let mut error = json!({"code":code,"message":message});
    if let Some(data) = data {
        error["data"] = data;
    }
    json!({"jsonrpc":"2.0","id":id,"error":error})
}

fn plain_header<'a>(headers: Headers<'a>, name: &str) -> Result<&'a str, ()> {
    let items = values(headers, name);
    let [value] = items.as_slice() else {
        return Err(());
    };
    if value.is_empty()
        || *value != value.trim()
        || !value.bytes().all(|c| (0x20..=0x7e).contains(&c))
    {
        return Err(());
    }
    Ok(*value)
}

fn name_header(headers: Headers<'_>) -> Result<String, ()> {
    let value = plain_header(headers, "Mcp-Name")?;
    match value
        .strip_prefix("=?base64?")
        .and_then(|value| value.strip_suffix("?="))
    {
        Some(encoded) => {
            String::from_utf8(STANDARD.decode(encoded).map_err(|_| ())?).map_err(|_| ())
        }
        None => Ok(value.to_owned()),
    }
}

fn transport_version(headers: Headers<'_>, request: &Value) -> Result<bool, Value> {
    if values(headers, "MCP-Protocol-Version").is_empty() {
        return Ok(false);
    }
    let version = plain_header(headers, "MCP-Protocol-Version").map_err(|()| {
        rpc_error(
            -32020,
            "invalid MCP request headers",
            request_id(request),
            None,
        )
    })?;
    if !VERSIONS.contains(&version) {
        return Err(rpc_error(
            -32022,
            "Unsupported protocol version",
            request_id(request),
            Some(json!({"supported":VERSIONS,"requested":version})),
        ));
    }
    if version != MODERN {
        return Ok(false);
    }
    let invalid_metadata = || {
        rpc_error(
            -32020,
            "invalid MCP request metadata",
            request_id(request),
            None,
        )
    };
    let params = request
        .get("params")
        .and_then(Value::as_object)
        .ok_or_else(invalid_metadata)?;
    let meta = params
        .get("_meta")
        .and_then(Value::as_object)
        .ok_or_else(invalid_metadata)?;
    if meta.get(META_VERSION).and_then(Value::as_str) != Some(version)
        || !meta.get(META_CAPABILITIES).is_some_and(Value::is_object)
    {
        return Err(invalid_metadata());
    }
    let method = plain_header(headers, "Mcp-Method").ok();
    let method_field = request.get("method").and_then(Value::as_str);
    let named = match method_field {
        Some("tools/call") => Some("name"),
        Some("resources/read") => Some("uri"),
        _ => None,
    };
    if method.is_none()
        || method != method_field
        || named.is_some_and(|field| {
            let header = name_header(headers).ok();
            header.is_none() || header.as_deref() != params.get(field).and_then(Value::as_str)
        })
    {
        return Err(rpc_error(
            -32020,
            "MCP request headers do not match the body",
            request_id(request),
            None,
        ));
    }
    Ok(true)
}

fn server_info(version: &str) -> Value {
    json!({"name":"skillstore","version":version})
}

fn modern(mut payload: Value, version: &str, ttl_ms: Option<u32>) -> Value {
    payload["resultType"] = "complete".into();
    payload["_meta"] = json!({"io.modelcontextprotocol/serverInfo":server_info(version)});
    if let Some(ttl) = ttl_ms {
        payload["ttlMs"] = ttl.into();
        payload["cacheScope"] = "private".into();
    }
    payload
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

fn skill_method(method: &str) -> bool {
    matches!(
        method,
        "skills/list"
            | "skills/get"
            | "resources/list"
            | "resources/templates/list"
            | "resources/read"
    )
}

/// Process exactly the body admitted by `admit`. The HTTP layer enforces full
/// framing; this also rejects a mismatched declared size before JSON parsing.
pub fn process(
    headers: Headers<'_>,
    body: &[u8],
    version: &str,
    catalog: Callback<'_>,
    skills: Option<Callback<'_>>,
) -> HttpReply {
    if body.len() > MAX_BODY {
        return empty(413, None);
    }
    if values(headers, "Content-Length")
        .first()
        .and_then(|length| length.parse::<usize>().ok())
        != Some(body.len())
    {
        return empty(400, None);
    }
    let Ok(request) = serde_json::from_slice::<Value>(body) else {
        return json_reply(400, rpc_error(-32700, "invalid JSON", Value::Null, None));
    };
    let modern_protocol = match transport_version(headers, &request) {
        Ok(modern) => modern,
        Err(error) => return json_reply(400, error),
    };
    if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || !request.is_object() {
        return json_reply(400, rpc_error(-32600, "invalid request", Value::Null, None));
    }
    let id = request_id(&request);
    let Some(method) = request.get("method").and_then(Value::as_str) else {
        if !id.is_null()
            && (request.get("result").is_some() != request.get("error").is_some())
            && request.get("method").is_none()
        {
            return empty(202, None);
        }
        return json_reply(400, rpc_error(-32600, "invalid request", Value::Null, None));
    };
    if request.get("id").is_none() {
        return empty(202, None);
    }
    if id.is_null() {
        return json_reply(
            400,
            rpc_error(-32600, "invalid request ID", Value::Null, None),
        );
    }
    let empty_params = Map::new();
    let params = match request.get("params") {
        None => &empty_params,
        Some(Value::Object(params)) => params,
        _ => return json_reply(200, rpc_error(-32602, "params must be an object", id, None)),
    };
    let rpc = |code, message, data| json_reply(200, rpc_error(code, message, id.clone(), data));
    let result = match method {
        "server/discover" if modern_protocol => {
            let mut capabilities = json!({"tools":{}});
            if skills.is_some() {
                capabilities["resources"] = json!({});
                capabilities["extensions"] = json!({(EXTENSION):{}});
            }
            modern(
                json!({"supportedVersions":VERSIONS,"capabilities":capabilities}),
                version,
                Some(300_000),
            )
        }
        method if modern_protocol && skill_method(method) && skills.is_some() => {
            match skills.expect("guard checked optional callback")(method, params) {
                Ok(value) if value.is_object() => modern(value, version, Some(0)),
                Err(CallError::NotFound | CallError::NotReviewed | CallError::Usage(_)) => {
                    let data = if method == "resources/read" {
                        params.get("uri").map(|uri| json!({"uri":uri}))
                    } else {
                        None
                    };
                    return rpc(-32602, "skill, resource or cursor not available", data);
                }
                _ => return rpc(-32603, "skill content unavailable", None),
            }
        }
        "initialize" if !modern_protocol => {
            let protocol = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|protocol| LEGACY.contains(protocol))
                .unwrap_or(LEGACY[0]);
            json!({"protocolVersion":protocol,"capabilities":{"tools":{}},"serverInfo":server_info(version)})
        }
        "ping" if modern_protocol => modern(json!({}), version, None),
        "ping" => json!({}),
        "tools/list" if modern_protocol => modern(json!({"tools":tools()}), version, Some(300_000)),
        "tools/list" => json!({"tools":tools()}),
        "tools/call" => {
            let result = match call_catalog(params, catalog) {
                Ok(data) => tool_result(data, false),
                Err(CallError::Usage(data)) => tool_result(data, true),
                Err(CallError::NotFound) => tool_result(
                    json!({"ok":false,"error":"not_found","message":"reviewed release not found"}),
                    true,
                ),
                Err(_) => return rpc(-32603, "catalog unavailable", None),
            };
            if modern_protocol {
                modern(result, version, None)
            } else {
                result
            }
        }
        _ => {
            return json_reply(
                if modern_protocol { 404 } else { 200 },
                rpc_error(-32601, "method not found", id, None),
            )
        }
    };
    json_reply(200, json!({"jsonrpc":"2.0","id":id,"result":result}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(request: Value, additional: &[(&str, &str)], skills: Option<Callback<'_>>) -> HttpReply {
        let body = serde_json::to_vec(&request).unwrap();
        let length = body.len().to_string();
        let mut headers = vec![("Content-Length", length.as_str())];
        headers.extend_from_slice(additional);
        process(
            &headers,
            &body,
            "0.2.0",
            &|name, _| {
                if name == "skillstore_inspect" {
                    Ok(json!({"status":"pending","private":"not disclosed"}))
                } else {
                    Ok(json!([{"versions":[{"status":"reviewed"},{"status":"withdrawn"}]}]))
                }
            },
            skills,
        )
    }

    #[test]
    fn legacy_initialize_notification_and_reviewed_only_inventory() {
        let initialized = run(
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
            &[],
            None,
        );
        assert_eq!(
            initialized.body.unwrap(),
            json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18",
            "capabilities":{"tools":{}},"serverInfo":{"name":"skillstore","version":"0.2.0"}}})
        );
        let notification = run(json!({"jsonrpc":"2.0","method":"tools/call"}), &[], None);
        assert_eq!(notification, empty(202, None));
        let inspected = run(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"skillstore_inspect","arguments":{"name":"demo"}}}), &[], None).body.unwrap();
        assert_eq!(inspected["result"]["isError"], true);
        assert!(!inspected.to_string().contains("not disclosed"));
        let found = run(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"skillstore_search"}}), &[], None).body.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(found["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap(),
            json!([{"versions":[{"status":"reviewed"}]}])
        );
    }

    #[test]
    fn modern_header_matching_and_optional_read_resources() {
        let params =
            json!({"uri":"fixture://café","_meta":{(META_VERSION):MODERN,(META_CAPABILITIES):{}}});
        let request = json!({"jsonrpc":"2.0","id":"x","method":"resources/read","params":params});
        let h = [
            ("mcp-protocol-version", MODERN),
            ("mcp-method", "resources/read"),
            ("mcp-name", "=?base64?Zml4dHVyZTovL2NhZsOp?="),
        ];
        assert_eq!(run(request.clone(), &h, None).status, 404);
        let result = run(
            request.clone(),
            &h,
            Some(&|_, _| Ok(json!({"contents":[]}))),
        )
        .body
        .unwrap();
        assert_eq!(result["result"]["ttlMs"], 0);
        let mismatch = run(request, &h[..2], None);
        assert_eq!(mismatch.status, 400);
        assert_eq!(mismatch.body.unwrap()["error"]["code"], -32020);
    }

    #[test]
    fn admission_keeps_python_order_and_never_reads_unapproved_body() {
        let h = [
            ("Host", "localhost:4011"),
            ("Authorization", "Bearer fixture"),
            ("Content-Type", "application/json; charset=utf-8"),
            ("Content-Length", "13"),
        ];
        assert_eq!(
            admit("POST", "/mcp", &h, 4011, true),
            Admission::ReadBody(13)
        );
        assert_eq!(
            admit("GET", "/mcp", &h, 4011, true),
            Admission::Reply(empty(405, Some(("Allow", "POST"))))
        );
        assert_eq!(
            admit("POST", "/mcp", &h, 4011, false),
            Admission::Reply(empty(401, Some(("WWW-Authenticate", "Bearer"))))
        );
        assert_eq!(
            admit("POST", "/mcp", &h, 4012, true),
            Admission::Reply(empty(403, None))
        );
    }
}
