#![cfg(any(target_os = "linux", target_os = "macos"))]

use rmcp::{
    model::{CallToolRequestParams, ProtocolVersion},
    service::{ClientLifecycleMode, ClientServiceExt},
    transport::{
        streamable_http_client::StreamableHttpClientTransportConfig, StreamableHttpClientTransport,
    },
    ServiceExt,
};
use serde_json::Value;
use std::{process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, BufReader};

#[tokio::test]
async fn official_sdk_client_discovers_the_authenticated_http_cli() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let temp = tempfile::tempdir().unwrap();
        let temp = temp.path().canonicalize().unwrap();
        let root = temp.join("registry");
        let key = temp.join("bearer");
        skillstore_port::init::init(&root, &["reviewer".to_owned()], "reader", "human").unwrap();
        skillstore_port::access_tokens::mint_to_file(
            &root,
            "reader",
            "agent",
            false,
            "2026-12-16T00:00:00Z",
            &key,
        )
        .unwrap();
        let token = std::fs::read_to_string(&key).unwrap();
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_skillstore-rust"))
            .arg("--store")
            .arg(root)
            .args(["serve-mcp", "--port", "0", "--skills"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        let startup = stderr.next_line().await.unwrap().unwrap();
        let url = startup
            .strip_prefix("Skillstore Rust MCP listening on ")
            .unwrap();
        assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/mcp"));
        let no_auth = StreamableHttpClientTransport::from_uri(url);
        assert!(().serve(no_auth).await.is_err());
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(url).auth_header(token.trim()),
        );
        let client = ()
            .serve_with_lifecycle(
                transport,
                ClientLifecycleMode::Discover {
                    preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                },
            )
            .await
            .unwrap();
        assert_eq!(
            client.peer_info().unwrap().protocol_version,
            ProtocolVersion::V_2026_07_28
        );
        let tools = client.list_all_tools().await.unwrap();
        assert_eq!(tools.len(), 2);
        let reply = client
            .call_tool(CallToolRequestParams::new("skillstore_search"))
            .await
            .unwrap();
        assert_eq!(reply.is_error, Some(false));
        assert_eq!(reply.into_typed::<Value>().unwrap(), serde_json::json!([]));
        assert!(client.list_all_resources().await.unwrap().is_empty());
        client.cancel().await.unwrap();
        child.kill().await.unwrap();
    })
    .await
    .unwrap();
}
