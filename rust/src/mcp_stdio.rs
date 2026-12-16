//! Skillstore MCP JSONL transport. The caller supplies only active tool definitions
//! and a dispatcher returning client-safe result/error payloads.
use serde_json::{json, Map, Value};
use std::fmt::Write as _;
use std::io::{self, BufRead, Write};

pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
const SUPPORTED_PROTOCOLS: [&str; 3] = ["2026-07-28", "2025-11-25", "2024-11-05"];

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

/// Process one bounded JSON value per line and flush each reply before reading the next.
/// `Err(payload)` from dispatch represents a structured, already sanitized tool error.
/// No transport errors, raw frames, or operation data are emitted to stderr.
pub fn serve<R: BufRead, W: Write, F>(
    mut reader: R,
    mut writer: W,
    version: &str,
    tools: &[Value],
    mut dispatch: F,
) -> io::Result<()>
where
    F: FnMut(&str, &Map<String, Value>) -> Result<Value, Value>,
{
    let mut frame = Vec::new();
    while let Some(oversize) = read_frame(&mut reader, &mut frame)? {
        let response = if oversize {
            Some(error(&Value::Null, -32602, "request exceeds size limit"))
        } else {
            match serde_json::from_slice::<Value>(&frame) {
                Ok(Value::Object(request)) => reply(&request, version, tools, &mut dispatch),
                Ok(_) => Some(error(&Value::Null, -32602, "request must be an object")),
                // Keep malformed frame diagnostics independent of input contents.
                Err(_) => Some(error(&Value::Null, -32602, "invalid JSON request")),
            }
        };
        if let Some(response) = response {
            serde_json::to_writer(&mut writer, &response).map_err(io::Error::other)?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
    }
    Ok(())
}

/// Skip an entire oversized line without allocating it or desynchronizing the next request.
fn read_frame(reader: &mut impl BufRead, bytes: &mut Vec<u8>) -> io::Result<Option<bool>> {
    bytes.clear();
    let mut received = false;
    let mut oversize = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(received.then_some(oversize));
        }
        received = true;
        let newline = buf.iter().position(|&byte| byte == b'\n');
        let len = newline.unwrap_or(buf.len());
        if !oversize && len <= MAX_FRAME_BYTES - bytes.len() {
            bytes.extend_from_slice(&buf[..len]);
        } else {
            oversize = true;
        }
        reader.consume(len + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(Some(oversize));
        }
    }
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn python_kind(value: &Value) -> &str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) if number.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

fn reply(
    request: &Map<String, Value>,
    version: &str,
    tools: &[Value],
    dispatch: &mut impl FnMut(&str, &Map<String, Value>) -> Result<Value, Value>,
) -> Option<Value> {
    // Key absence is a notification; an explicitly null id still expects a reply.
    let id = request.get("id")?;
    let result = match request.get("method").and_then(Value::as_str) {
        Some("initialize") => {
            let requested = request
                .get("params")
                .and_then(|params| params.get("protocolVersion"));
            let protocol = match requested {
                None | Some(Value::Null) => SUPPORTED_PROTOCOLS[2],
                Some(Value::String(version)) if SUPPORTED_PROTOCOLS.contains(&version.as_str()) => {
                    version
                }
                _ => SUPPORTED_PROTOCOLS[0],
            };
            json!({"protocolVersion":protocol,"capabilities":{"tools":{}},"serverInfo":{"name":"skillstore","version":version}})
        }
        Some("ping") => json!({}),
        Some("tools/list") => json!({"tools":tools}),
        Some("tools/call") => {
            let empty = Map::new();
            let params = match request.get("params") {
                None => &empty,
                Some(Value::Object(value)) => value,
                Some(other) => {
                    let message = format!("'{}' object has no attribute 'get'", python_kind(other));
                    return Some(error(id, -32602, &message));
                }
            };
            let name = params.get("name").and_then(Value::as_str);
            let args = match params.get("arguments") {
                None => Some(&empty),
                Some(value) => value.as_object(),
            };
            match validated(tools, name, args) {
                Ok((name, args)) => match dispatch(name, args) {
                    Ok(data) => tool_result(&data, false),
                    Err(data) => tool_result(&data, true),
                },
                Err(message) => tool_result(
                    &json!({"ok":false,"error":"usage_error","message":message}),
                    true,
                ),
            }
        }
        _ => return Some(error(id, -32601, "method not found")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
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

fn tool_result(data: &Value, is_error: bool) -> Value {
    let mut text = String::new();
    write_text_json(data, &mut text);
    json!({"content":[{"type":"text","text":text}],"isError":is_error})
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
    use std::io::Cursor;

    fn run(frames: &[u8], tools: &[Value], calls: &mut Vec<String>) -> Vec<Value> {
        let mut output = Vec::new();
        serve(
            Cursor::new(frames),
            &mut output,
            "test",
            tools,
            |name, args| {
                calls.push(name.into());
                if name == "skillstore_status" {
                    Err(json!({"ok":false,"error":"store_unavailable","message":"offline"}))
                } else {
                    Ok(json!({"name":args["name"],"versions":["一🦉"]}))
                }
            },
        )
        .unwrap();
        output
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect()
    }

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
    fn negotiation_notifications_and_null_ids_are_ordered() {
        let rows = run(
            br#"{"method":"ping"}
{"id":null,"method":"ping"}
{"id":1,"method":"initialize"}
{"id":2,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}
{"id":3,"method":"initialize","params":{"protocolVersion":[]}}
{"id":4,"method":"unknown"}"#,
            &[],
            &mut vec![],
        );
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0], json!({"jsonrpc":"2.0","id":null,"result":{}}));
        assert_eq!(rows[1]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(rows[2]["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(rows[3]["result"]["protocolVersion"], "2026-07-28");
        assert_eq!(rows[4], error(&json!(4), -32601, "method not found"));
    }

    #[test]
    fn only_advertised_valid_calls_dispatch() {
        let mut calls = vec![];
        let tools: Vec<_> = definitions(true, true)
            .into_iter()
            .filter(|tool| {
                matches!(
                    tool["name"].as_str(),
                    Some("skillstore_inspect" | "skillstore_status")
                )
            })
            .collect();
        let rows = run(
            br#"{"id":0,"method":"tools/list"}
{"id":1,"method":"tools/call","params":{"name":"skillstore_submit"}}
{"id":2,"method":"tools/call","params":{"name":"skillstore_inspect","arguments":{"name":20}}}
{"id":3,"method":"tools/call","params":null}
{"id":4,"method":"tools/call","params":{"name":"skillstore_inspect","arguments":{"name":"a"}}}
{"id":5,"method":"tools/call","params":{"name":"skillstore_status"}}
"#,
            &tools,
            &mut calls,
        );
        assert_eq!(rows[0]["result"]["tools"], json!(tools));
        assert_eq!(rows[1]["result"]["isError"], true);
        assert!(rows[1]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("unknown tool"));
        assert!(rows[2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("invalid tool arguments"));
        assert_eq!(
            rows[3],
            error(
                &json!(3),
                -32602,
                "'NoneType' object has no attribute 'get'"
            )
        );
        assert_eq!(
            rows[4]["result"]["content"][0]["text"],
            r#"{"name": "a", "versions": ["\u4e00\ud83e\udd89"]}"#
        );
        assert_eq!(rows[5]["result"]["isError"], true);
        assert_eq!(calls, ["skillstore_inspect", "skillstore_status"]);
    }

    #[test]
    fn invalid_or_oversized_frames_preserve_following_messages() {
        let mut frames = b"[]\n{\n".to_vec();
        frames.extend(std::iter::repeat_n(b' ', MAX_FRAME_BYTES + 1));
        frames.extend_from_slice(b"\n{\"id\":42,\"method\":\"ping\"}\n");
        let rows = run(&frames, &[], &mut vec![]);
        assert_eq!(
            rows[0],
            error(&Value::Null, -32602, "request must be an object")
        );
        assert_eq!(rows[1], error(&Value::Null, -32602, "invalid JSON request"));
        assert_eq!(
            rows[2],
            error(&Value::Null, -32602, "request exceeds size limit")
        );
        assert_eq!(rows[3]["id"], 42);
    }
}
