#![cfg(any(target_os = "linux", target_os = "macos"))]

use rmcp::{model::CallToolRequestParams, transport::TokioChildProcess, ServiceExt};
use serde_json::Value;
use std::time::Duration;

/// Exercise the same subprocess launch that a real harness uses. SDK discovery,
/// tool advertisement, valid results and rejected private/invalid calls all cross
/// real pipes, not an in-process transport.
#[tokio::test]
async fn official_sdk_client_can_discover_and_use_cli() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        let mut process = tokio::process::Command::new(env!("CARGO_BIN_EXE_skillstore-rust"));
        process
            .args(["mcp", "--target"])
            .arg(&target)
            .env_remove("SKILLSTORE_TOKEN")
            .env_remove("SKILLSTORE_STORE")
            .env_remove("SKILLSTORE_ACTOR");
        let client = ().serve(TokioChildProcess::new(process).unwrap()).await.unwrap();
        assert_eq!(
            client
                .peer_info()
                .unwrap()
                .server_info
                .as_ref()
                .unwrap()
                .name,
            "skillstore"
        );
        let tools = client.list_all_tools().await.unwrap();
        assert_eq!(tools.len(), 7);
        assert!(!tools.iter().any(
            |tool| tool.name == "skillstore_submit" || tool.name == "skillstore_backup_hermes"
        ));

        let result = client
            .call_tool(CallToolRequestParams::new("skillstore_status"))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(false));
        assert!(result.into_typed::<Value>().unwrap().is_object());

        for (tool, expected) in [
            ("skillstore_submit", "unknown tool"),
            ("skillstore_inspect", "invalid tool arguments"),
        ] {
            let result = client
                .call_tool(CallToolRequestParams::new(tool))
                .await
                .unwrap();
            assert_eq!(result.is_error, Some(true));
            let data: Value = result.into_typed().unwrap();
            assert_eq!(data["error"], "usage_error");
            assert_eq!(data["message"], expected);
        }
        assert!(!target.join("fixture").exists());
        client.cancel().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn oversized_jsonl_request_is_rejected_without_losing_next_request() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    tokio::time::timeout(Duration::from_secs(15), async {
        let temp = tempfile::tempdir().unwrap();
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_skillstore-rust"))
            .args(["mcp", "--target"])
            .arg(temp.path().join("target"))
            .env_remove("SKILLSTORE_STORE")
            .env_remove("SKILLSTORE_TOKEN")
            .env_remove("SKILLSTORE_ACTOR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        input.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{},\"clientInfo\":{\"name\":\"stdio-test\",\"version\":\"1\"}}}\n").await.unwrap();
        let response: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(response["result"]["protocolVersion"], "2025-11-25");
        input.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.unwrap();
        let extra = " ".repeat(skillstore_port::mcp_stdio::MAX_FRAME_BYTES);
        input.write_all(format!("{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\",\"params\":{{\"padding\":\"{extra}\"}}}}\n").as_bytes()).await.unwrap();
        input.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n").await.unwrap();
        let response: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(response["id"], 2);
        assert_eq!(response["error"]["code"], -32600);
        let response: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(response["id"], 3);
        assert!(response["result"].is_object());
        drop(input);
        assert!(child.wait().await.unwrap().success());
    }).await.unwrap();
}
